// The application's event bus.
//
//   const off = on('selection', node => {});  off();
//   emit('selection', node);
//
// Events (name: argument):
//   selection     the node selected in the Object Explorer, or null
//   hover         the node under the pointer in the Object Explorer, or null
//   connections   the list of registered servers changed: [connection]
//   registered    a new server was registered: { name }
//   status        a server's health was checked: { name, status }
//   server        a server's objects or connection state changed: { name }
//   disconnect    a server was disconnected or removed: { name }
//   tab           the active tab of the workspace changed: { id, kind, view } or null
//   layout        "Reset Layout" ran
//   commands      something that decides what is enabled changed
//   theme         the theme preference was applied

const listeners = new Map();

export function on(name, fn) {
  if (!listeners.has(name)) listeners.set(name, new Set());
  listeners.get(name).add(fn);
  return () => listeners.get(name).delete(fn);
}

export function emit(name, detail) {
  for (const fn of [...(listeners.get(name) || [])]) fn(detail);
}
