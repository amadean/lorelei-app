"""Feature modules. Each ``<name>.py`` here is loaded at startup by ``server._load_features``.

Contract (see ``lorelei.kit`` for the helpers a feature may use):
  router: fastapi.APIRouter with prefix "/api/<name>"  (required if the feature has endpoints)
  TITLE: str                                         (human name, optional)
  WEB: bool / WEB_CSS: bool                          (ships web/assets/features/<name>.js / .css)
  SCHEMA: str                                        (CREATE TABLE IF NOT EXISTS <name>_...; optional)
  setup(app): optional startup hook
A feature only adds files; it never edits core modules or other features.
"""
