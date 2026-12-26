// The layout tree of a dock (js/shell/dock.js), without any DOM.
//
//   box   { dir: 'row' | 'column', size, fixed, children: [node, ...] }
//   stack { stack: 'main', group, size, fixed, tabs: ['id', ...], active }
//
// size is a weight among the siblings, or pixels when fixed is true. Tabs
// move only between stacks of the same group.

const isStack = n => Boolean(n.stack);

export function stacks(node, out = []) {
  if (isStack(node)) out.push(node);
  else for (const c of node.children) stacks(c, out);
  return out;
}

function parentOf(root, node) {
  if (isStack(root)) return null;
  if (root.children.includes(node)) return root;
  for (const c of root.children) {
    const p = parentOf(c, node);
    if (p) return p;
  }
  return null;
}

/** Removes empty stacks (except those in `keep`) and boxes with one child. */
export function tidy(node, keep) {
  if (isStack(node)) return node.tabs.length || keep.includes(node.stack) ? node : null;
  const children = node.children.map(c => tidy(c, keep)).filter(Boolean);
  if (!children.length) return null;
  if (children.length === 1) return Object.assign(children[0], { size: node.size, fixed: node.fixed });
  node.children = children;
  return node;
}

/** Puts the stack `fresh` on one side of `target`: left, right, top or bottom. */
export function insertBeside(root, target, fresh, side) {
  const dir = side === 'left' || side === 'right' ? 'row' : 'column';
  const before = side === 'left' || side === 'top';
  const parent = parentOf(root, target);
  const half = target.fixed ? 1 : (target.size || 1) / 2;
  if (parent && parent.dir === dir && !target.fixed) {
    target.size = half;
    fresh.size = half;
    parent.children.splice(parent.children.indexOf(target) + (before ? 0 : 1), 0, fresh);
    return root;
  }
  const box = { dir, size: target.size, fixed: target.fixed, children: before ? [fresh, target] : [target, fresh] };
  target.size = fresh.size = 1;
  target.fixed = false;
  if (!parent) return box;
  parent.children[parent.children.indexOf(target)] = box;
  return root;
}

/** What is stored: the tree with only the tabs that `lasting` accepts. */
export function serialise(node, lasting) {
  if (isStack(node)) {
    const tabs = node.tabs.filter(lasting);
    return { stack: node.stack, group: node.group, size: node.size, fixed: node.fixed, tabs, active: tabs.includes(node.active) ? node.active : tabs[0] };
  }
  return { dir: node.dir, size: node.size, fixed: node.fixed, children: node.children.map(c => serialise(c, lasting)) };
}

/** A stored layout, checked: unknown and repeated tabs are dropped. Null if unusable. */
export function restore(data, known, used = new Set()) {
  if (!data || typeof data !== 'object') return null;
  const size = Number(data.size) > 0 ? Number(data.size) : 1;
  const fixed = data.fixed === true;
  if (typeof data.stack === 'string' && Array.isArray(data.tabs)) {
    const tabs = data.tabs.filter(id => known(id) && !used.has(id));
    for (const id of tabs) used.add(id);
    return { stack: data.stack, group: String(data.group || 'main'), size, fixed, tabs, active: tabs.includes(data.active) ? data.active : tabs[0] };
  }
  if ((data.dir !== 'row' && data.dir !== 'column') || !Array.isArray(data.children) || !data.children.length || data.children.length > 12) return null;
  const children = data.children.map(c => restore(c, known, used));
  return children.includes(null) ? null : { dir: data.dir, size, fixed, children };
}
