// Formatting, escaping and browser storage helpers without any UI.

/**
 * v in the first unit whose limit the rounded number stays below, so that
 * 1023.99 KiB reads 1.00 MiB. units: [name, size of the next one].
 */
function scaled(v, units, digits) {
  let text = '';
  for (const [unit, limit] of units) {
    text = v.toFixed(digits(v, unit));
    if (Math.abs(text) < limit) return `${text} ${unit}`;
    v /= limit;
  }
  return text;
}

export const fmt = {
  num(n, digits = 0) {
    if (n === null || n === undefined || !isFinite(n)) return '–';
    return Number(n).toLocaleString(undefined, { maximumFractionDigits: digits, minimumFractionDigits: 0 });
  },
  rate(n) {
    if (n === null || n === undefined || !isFinite(n)) return '–';
    if (n === 0) return '0';
    if (n < 1) return Number(n).toFixed(2);
    if (n < 100) return Number(n).toFixed(1);
    return fmt.num(n);
  },
  bytes(n) {
    if (n === null || n === undefined || !isFinite(n)) return '–';
    return scaled(Number(n), [['B', 1024], ['KiB', 1024], ['MiB', 1024], ['GiB', 1024], ['TiB', 1024], ['PiB', Infinity]], (v, unit) => (unit === 'B' ? 0 : v < 10 ? 2 : 1));
  },
  ms(n) {
    if (n === null || n === undefined || !isFinite(n)) return '–';
    return scaled(n * 1000, [['µs', 1000], ['ms', 1000], ['s', Infinity]], (v, unit) => (unit === 'µs' ? 0 : unit === 's' || v < 10 ? 2 : 1));
  },
  us(n) {
    if (n === null || n === undefined || !isFinite(n)) return '–';
    return fmt.ms(n / 1000);
  },
  pct(x) {
    if (x === null || x === undefined || !isFinite(x)) return '–';
    return `${(x * 100).toFixed(1)}%`;
  },
  age(ms) {
    if (ms === null || ms === undefined || !isFinite(ms)) return '–';
    return scaled(ms / 1000, [['s', 60], ['min', 60], ['h', 24], ['d', Infinity]], () => 1);
  },
  /** How long a statement took: 0.9 msec, 67 msec, 1 secs 115 msec, 2 min 5 secs. */
  runtime(ms) {
    if (ms === null || ms === undefined || !isFinite(ms)) return '–';
    const tenths = Math.round(ms * 10) / 10, whole = Math.round(ms), secs = Math.round(ms / 1000);
    if (tenths < 10) return `${tenths} msec`;
    if (whole < 1000) return `${whole} msec`;
    if (whole < 60000) return `${Math.floor(whole / 1000)} secs ${whole % 1000} msec`;
    return `${Math.floor(secs / 60)} min ${secs % 60} secs`;
  },
  time(v) {
    if (!v) return '–';
    const d = new Date(v);
    return isNaN(d) ? String(v) : d.toLocaleString();
  },
  /** 00:00:00.123, as in the Query Tool's status bar. */
  clock(ms) {
    if (!isFinite(ms)) return '–';
    const t = Math.max(0, Math.round(ms));
    const p = (n, w = 2) => String(n).padStart(w, '0');
    return `${p(Math.floor(t / 3600000))}:${p(Math.floor(t / 60000) % 60)}:${p(Math.floor(t / 1000) % 60)}.${p(t % 1000, 3)}`;
  },
};

/** "1 row", "2 rows" */
export function plural(n, one, many = `${one}s`) {
  return `${fmt.num(n)} ${n === 1 ? one : many}`;
}

/** 20261225-231500, for file and backup names. */
export function stamp() {
  const d = new Date();
  const p = n => String(n).padStart(2, '0');
  return `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}${p(d.getSeconds())}`;
}

/**
 * Text from the server for one line of the page: characters that would change
 * the order of the text around them are shown by their number.
 */
export function markOrder(s) {
  return s.replace(/[\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g, c => `[U+${c.charCodeAt(0).toString(16).toUpperCase().padStart(4, '0')}]`);
}

/** Escape a string for a StrataQL single-quoted literal. */
export function sqlString(s) {
  return `'${String(s).replace(/'/g, "''")}'`;
}

/** Escape LIKE metacharacters (backslash is the escape character). */
export function likeEscape(s) {
  return String(s).replace(/[\\%_]/g, m => `\\${m}`);
}

export function randomId(prefix = 'ss') {
  const b = new Uint8Array(8);
  crypto.getRandomValues(b);
  return prefix + Array.from(b, x => x.toString(16).padStart(2, '0')).join('');
}

export function storageGet(key, fallback) {
  try {
    const v = localStorage.getItem(key);
    return v === null ? fallback : JSON.parse(v);
  } catch {
    return fallback;
  }
}

export function storageSet(key, value) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch {
    // Storage full or disabled: what is kept there is a convenience only.
  }
}

/** Settle a promise into {ok, v} or {ok, e}. */
export const settle = p => p.then(v => ({ ok: true, v }), e => ({ ok: false, e }));

export function clamp(v, min, max) {
  return Math.min(max, Math.max(min, v));
}

export const IS_MAC = /Mac|iPhone|iPad/.test(navigator.platform || '');
