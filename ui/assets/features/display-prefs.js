// Local mirror of the server's step tables (app/lorelei/features/display.py).
// It only exists so the very first paint, before /api/display/prefs answers, already
// has the reader's own settings instead of a flash of default type.
export const DEFAULTS = {
  size: 3, line: 3, para: 1, measure: 3,
  align: 'left', font: 'ui', hl: 'mark', color: 'mark',
  focus: false, listen: false,
};

export const LOCAL_OPTIONS = {
  size: [{ v: 1, label: 'Small', value: 17 }, { v: 2, label: 'Compact', value: 18 }, { v: 3, label: 'Normal', value: 19 },
    { v: 4, label: 'Large', value: 21 }, { v: 5, label: 'Largest', value: 23 }],
  line: [{ v: 1, label: 'Tight', value: 1.45 }, { v: 2, label: 'Snug', value: 1.55 }, { v: 3, label: 'Normal', value: 1.66 },
    { v: 4, label: 'Loose', value: 1.85 }, { v: 5, label: 'Loosest', value: 2.05 }],
  para: [{ v: 1, label: 'Tight', value: 6 }, { v: 2, label: 'Normal', value: 12 }, { v: 3, label: 'Wide', value: 20 },
    { v: 4, label: 'Widest', value: 30 }],
  measure: [{ v: 1, label: 'Narrow', value: 560 }, { v: 2, label: 'Normal', value: 640 }, { v: 3, label: 'Wide', value: 720 },
    { v: 4, label: 'Full', value: 880 }],
  align: ['left', 'justify'],
  font: ['ui', 'book'],
  hl: ['mark', 'underline', 'sentence', 'none'],
  color: ['mark', 'accent', 'ink'],
  focus: [false, true],
  listen: [false, true],
};
