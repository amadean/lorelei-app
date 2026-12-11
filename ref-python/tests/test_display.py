"""Reading display preferences: defaults, validation, merging, persistence.

Spec first: a reader may send any patch, and the only outcomes are a stored value from
the documented table or a 422 that says what was wrong. Nothing is coerced, nothing is
half-saved.
"""
from __future__ import annotations

import importlib

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient
from hypothesis import HealthCheck, given, settings as hyp_settings
import hypothesis.strategies as st


@pytest.fixture()
def env(tmp_path, monkeypatch):
    monkeypatch.setenv("LORELEI_DATA", str(tmp_path / "data"))
    monkeypatch.delenv("LORELEI_PASSWORD", raising=False)
    import lorelei.config as config
    importlib.reload(config)
    import lorelei.store as store
    importlib.reload(store)
    import lorelei.kit as kit
    importlib.reload(kit)
    import lorelei.features.display as display
    importlib.reload(display)
    app = FastAPI()
    app.include_router(display.router)
    with TestClient(app) as c:
        c.display = display
        c.store = store
        yield c


def _get(c):
    r = c.get("/api/display/prefs")
    assert r.status_code == 200, r.text
    return r.json()


def test_feature_flags_and_prefix(env):
    d = env.display
    assert d.WEB is True and d.WEB_CSS is True
    assert d.router.prefix == "/api/display"
    assert d.TITLE


def test_defaults_are_the_documented_table(env):
    body = _get(env)
    assert body["prefs"] == env.display.DEFAULTS
    opts = body["options"]
    assert [o["v"] for o in opts["size"]] == [1, 2, 3, 4, 5]
    assert [o["value"] for o in opts["size"]] == [17, 18, 19, 21, 23]
    assert [o["value"] for o in opts["line"]] == [1.45, 1.55, 1.66, 1.85, 2.05]
    assert [o["value"] for o in opts["para"]] == [6, 12, 20, 30]
    assert [o["value"] for o in opts["measure"]] == [560, 640, 720, 880]
    assert opts["align"] == ["left", "justify"]
    assert opts["font"] == ["ui", "book"]
    assert opts["hl"] == ["mark", "underline", "sentence", "none"]
    assert opts["color"] == ["mark", "accent", "ink"]


def test_every_default_is_a_valid_option(env):
    body = _get(env)
    for key, value in body["defaults"].items():
        allowed = body["options"][key]
        if isinstance(value, bool):
            assert value in allowed, key
        elif isinstance(value, int) and key in ("size", "line", "para", "measure"):
            assert value in [o["v"] for o in allowed], key
        else:
            assert value in allowed, key


def test_put_full_roundtrip(env):
    want = {"size": 5, "line": 4, "para": 3, "measure": 4, "align": "justify",
            "font": "book", "hl": "sentence", "color": "ink", "focus": True, "listen": True}
    r = env.put("/api/display/prefs", json=want)
    assert r.status_code == 200, r.text
    assert r.json()["prefs"] == want
    assert _get(env)["prefs"] == want


def test_partial_patch_merges(env):
    assert env.put("/api/display/prefs", json={"size": 5}).json()["prefs"]["size"] == 5
    r = env.put("/api/display/prefs", json={"align": "justify"})
    p = r.json()["prefs"]
    assert p["size"] == 5 and p["align"] == "justify"
    assert p["line"] == env.display.DEFAULTS["line"] and p["focus"] is False


def test_empty_patch_is_a_no_op(env):
    before = _get(env)["prefs"]
    assert env.put("/api/display/prefs", json={}).json()["prefs"] == before


@pytest.mark.parametrize("bad", [
    {"size": 0}, {"size": 6}, {"size": "3"}, {"size": 3.0}, {"size": True},
    {"line": 9}, {"para": -1}, {"measure": 2.5},
    {"align": "center"}, {"align": ""}, {"font": "comic"}, {"font": 1},
    {"hl": "bionic"}, {"hl": None}, {"color": "purple"},
    {"focus": "yes"}, {"focus": 1}, {"listen": None},
    {"nope": 1}, {"size ": 2},
])
def test_bad_values_are_rejected_and_nothing_is_stored(env, bad):
    before = _get(env)["prefs"]
    r = env.put("/api/display/prefs", json=bad)
    assert r.status_code == 422, (bad, r.status_code, r.text)
    assert _get(env)["prefs"] == before


def test_error_message_names_the_setting(env):
    r = env.put("/api/display/prefs", json={"hl": "bionic"})
    assert r.status_code == 422
    assert "hl" in r.text and "mark" in r.text


def test_non_object_body_is_rejected(env):
    assert env.put("/api/display/prefs", json=[1, 2]).status_code == 422


@given(st.dictionaries(st.text(min_size=1, max_size=12), st.one_of(st.integers(), st.text(), st.booleans(), st.none()),
                       max_size=4))
@hyp_settings(max_examples=60, deadline=None, suppress_health_check=[HealthCheck.function_scoped_fixture])
def test_random_patches_never_500(env, patch):
    r = env.put("/api/display/prefs", json=patch)
    assert r.status_code in (200, 422), (patch, r.status_code, r.text)
    if r.status_code == 200:
        body = r.json()["prefs"]
        assert body["size"] in (1, 2, 3, 4, 5)
        assert body["hl"] in ("mark", "underline", "sentence", "none")


def test_prefs_survive_a_module_reload(env):
    env.put("/api/display/prefs", json={"size": 4, "font": "book", "listen": True})
    import lorelei.features.display as display
    importlib.reload(display)
    app = FastAPI()
    app.include_router(display.router)
    with TestClient(app) as c:
        p = c.get("/api/display/prefs").json()["prefs"]
    assert p["size"] == 4 and p["font"] == "book" and p["listen"] is True


def test_only_one_namespaced_row_is_written(env):
    env.put("/api/display/prefs", json={"size": 2})
    rows = env.store.q("select k from settings where k like 'display:%'")
    assert [r["k"] for r in rows] == ["display:prefs"]
    assert env.store.one("select v from settings where k = 'display:prefs'")["v"].startswith("{")


def test_a_stale_stored_value_falls_back_to_the_default(env):
    env.store.q("insert or replace into settings (k, v) values ('display:prefs', ?)",
                '{"size": 99, "align": "sideways", "focus": true, "hl": "underline"}')
    p = _get(env)["prefs"]
    assert p["size"] == env.display.DEFAULTS["size"]
    assert p["align"] == env.display.DEFAULTS["align"]
    assert p["focus"] is True and p["hl"] == "underline"
