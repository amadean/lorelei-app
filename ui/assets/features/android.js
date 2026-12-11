// Android app: download the sideload APK from Settings, with the three install steps.
// The build details come from /api/android/info (version, size), which the backend reads
// from dist/Lorelei.json written by android/build.sh.

export default function init(host) {
  const { h, icon } = host.ui;

  const size = (n) => (n >= 1048576 ? `${(n / 1048576).toFixed(1)} MB` : `${Math.max(1, Math.round(n / 1024))} KB`);

  host.add('settingsSections', {
    id: 'android',
    order: 40,
    render: (container) => {
      const meta = h('p', { class: 'small muted', text: 'Checking the build' });
      const link = h('a', {
        class: 'key key--ink and__dl',
        href: '/download/lorelei.apk',
        download: 'Lorelei.apk',
        hidden: true,
      }, icon('download'), h('span', { text: 'Download the app' }));
      const steps = h('ol', { class: 'small muted and__steps' },
        h('li', { text: 'Download the file on your phone and open it. Android asks once to allow installs from your browser.' }),
        h('li', { text: 'Install and open Lorelei. Keep Tailscale signed in so the app can reach your library.' }),
        h('li', { text: 'Share a link or a file to Lorelei from any app to add it to your library.' }));

      container.append(h('section', { class: 'and', id: 'androidApp' },
        h('h3', { class: 'h3', text: 'Android app' }), meta, link, steps));

      host.api.get('/api/android/info').then((info) => {
        if (!info || info.available === false) {
          meta.textContent = 'The app is not built yet.';
          return;
        }
        const bits = [`Version ${info.version || '1.0.0'}`];
        if (info.size) bits.push(size(info.size));
        meta.textContent = bits.join(', ');
        link.hidden = false;
      }).catch(() => { meta.textContent = 'Could not read the build details.'; });
    },
  });
}
