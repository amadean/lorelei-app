// Example plugin: a "Word count" row in the reader's "This document" sheet.
export default function init(host) {
  host.add('docActions', {
    id: 'wordcount', label: 'Word count', sub: 'How long is this?', icon: 'text', order: 900,
    when: ({ doc }) => !!doc,
    run: async ({ doc }) => {
      const r = await host.api.get(`/api/wordcount/${encodeURIComponent(doc.id)}`);
      host.ui.toast(`${r.words.toLocaleString()} words, about ${r.minutes} min read aloud`);
    },
  });
}
