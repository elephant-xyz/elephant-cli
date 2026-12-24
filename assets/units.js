// Source units: the paths of the values a county page holds, in one canonical
// form (docs/source-units.md). `units` and `learn-selectors` run this file, and
// county scripts get it as `require('units')`, so the paths a script maps and
// the paths a page holds come from the same code.
//
// One function expression, called with cheerio (or a zero-arg loader for it); it returns the API.
(function (cheerio) {
  let resolvedCheerio = typeof cheerio === 'function' ? null : cheerio;
  const getCheerio = () => resolvedCheerio || (resolvedCheerio = cheerio());
  // Text that holds no value: script and style bodies, template contents.
  const SILENT = new Set(['script', 'style', 'noscript', 'template']);
  // Attributes whose value is content rather than layout.
  const CONTENT = ['href', 'src', 'value', 'alt', 'title'];
  const IDENTIFIER = /^[A-Za-z_$][A-Za-z0-9_$]*$/;

  const squeeze = (text) => text.replace(/\s+/g, ' ').trim();

  // The XPath step of one node among its siblings: `name[n]` or `text()[n]`, n from 1. The steps of all of a
  // node's siblings are worked out together the first time one of them is asked for, and kept: a path walks up
  // through every ancestor, and counting the siblings before each one again would cost, for a cell in row 1,500
  // of a table, thousands of steps per path. A parsed page is not changed while its paths are read.
  const steps = new WeakMap();
  const sibling = (node) => {
    const text = node.type === 'text';
    let index = 1;
    for (let before = node.prev; before; before = before.prev) {
      if (text ? before.type === 'text' : before.type !== 'text' && before.name === node.name) index += 1;
    }
    return text ? `text()[${index}]` : `${node.name}[${index}]`;
  };
  const step = (node) => {
    const known = steps.get(node);
    if (known !== undefined) return known;
    const parent = node.parent;
    if (!parent || !parent.children) return sibling(node);
    const counts = new Map();
    for (const child of parent.children) {
      const name = child.type === 'text' ? 'text()' : child.name;
      const index = (counts.get(name) || 0) + 1;
      counts.set(name, index);
      steps.set(child, `${name}[${index}]`);
    }
    return steps.has(node) ? steps.get(node) : sibling(node);
  };

  // The absolute, indexed XPath of an element or text node, optionally of one of its attributes.
  const path = (node, attribute) => {
    const target = node && node.cheerio ? node[0] : node;
    if (!target || target.type === 'root') throw new Error('units.path needs an element or a text node');
    const steps = [];
    for (let at = target; at && at.type !== 'root'; at = at.parent) steps.unshift(step(at));
    return '/' + steps.join('/') + (attribute ? `/@${attribute}` : '');
  };

  // The JSONPath of a value reached by these keys from the root.
  const jsonPath = (keys) =>
    '$' +
    keys
      .map((key) => {
        if (typeof key === 'number') return `[${key}]`;
        if (IDENTIFIER.test(key)) return `.${key}`;
        return `['${key.replace(/\\/g, '\\\\').replace(/'/g, "\\'")}']`;
      })
      .join('');

  // Every unit at or under an element: its non-blank text nodes and content attributes, in document order.
  const collect = (node, out) => {
    if (node.type === 'text') {
      const value = squeeze(node.data);
      if (value) out.push({ path: path(node), value });
      return out;
    }
    if (node.type !== 'tag' && node.type !== 'root') return out;
    if (node.type === 'tag') {
      if (SILENT.has(node.name)) return out;
      const hidden = node.name === 'input' && (node.attribs.type || '').toLowerCase() === 'hidden';
      for (const name of CONTENT) {
        if (hidden && name === 'value') continue;
        const value = squeeze(node.attribs[name] || '');
        if (value) out.push({ path: path(node, name), value });
      }
    }
    for (const child of node.children || []) collect(child, out);
    return out;
  };

  // Every scalar leaf of a JSON value; null and empty strings hold no value.
  const leaves = (value, keys, out) => {
    if (Array.isArray(value)) value.forEach((item, index) => leaves(item, keys.concat(index), out));
    else if (value !== null && typeof value === 'object')
      Object.keys(value).forEach((key) => leaves(value[key], keys.concat(key), out));
    else if (value !== null && value !== '') out.push({ path: jsonPath(keys), value });
    return out;
  };

  const kind = (text) => (/^\s*[[{]/.test(text) ? 'json' : 'html');

  // The units of a page given as text: `{ kind, units: [{ path, value }] }`.
  const page = (text) => {
    if (kind(text) === 'json') return { kind: 'json', units: leaves(JSON.parse(text), [], []) };
    return { kind: 'html', units: collect(getCheerio().load(text).root()[0], []) };
  };

  // The units under what a script selected: a cheerio selection, an element or a text node.
  const within = (selection) => {
    const nodes = selection && selection.cheerio ? selection.toArray() : [selection];
    return nodes.flatMap((node) => collect(node, [])).map((unit) => unit.path);
  };

  // The paths of the units at or under `keys` of a parsed JSON page, in the order `page` lists them.
  const withinJson = (root, keys) => {
    let node = root;
    const resolved = [];
    for (const step of keys) {
      if (node === null || typeof node !== 'object' || !Object.prototype.hasOwnProperty.call(node, step)) return [];
      // JS accepts "0" for an array index and 0 for an object key. Paths reflect the container.
      if (Array.isArray(node) && step === 'length') return [];
      resolved.push(Array.isArray(node) ? Number(step) : String(step));
      node = node[step];
    }
    return leaves(node, resolved, []).map((unit) => unit.path);
  };

  const key = (unit) => unit.path + '\u0000' + JSON.stringify(unit.value);

  // HTML parts must be on 90% of the samples; JSON parts on all of them, because a value most
  // records share (`homestead: false`) is still data.
  const DEFAULT = { html: 0.9, json: 1 };

  // The parts (path and value) found identically on at least `threshold` of the pages.
  const learn = (texts, given) => {
    const pages = texts.map(page);
    const kinds = new Set(pages.map((found) => found.kind));
    if (kinds.size !== 1) throw new Error('the samples mix HTML and JSON pages');
    const found = pages[0].kind;
    const threshold = given == null ? DEFAULT[found] : given;
    if (found === 'json' && threshold < 1) throw new Error('JSON parts are learned only from values identical on every sample (threshold 1)');
    const needed = Math.ceil(threshold * pages.length - 1e-9);
    const counts = new Map();
    for (const one of pages) {
      for (const unit of one.units) {
        const seen = counts.get(key(unit));
        if (seen) seen.count += 1;
        else counts.set(key(unit), { unit, count: 1 });
      }
    }
    const parts = [...counts.values()].filter((seen) => seen.count >= needed).map((seen) => seen.unit);
    return { kind: found, samples: pages.length, threshold, parts };
  };

  // A page's units, each marked kept unless it is one of the parts.
  const strip = (text, parts) => {
    const found = page(text);
    const known = new Set(parts.map(key));
    return { kind: found.kind, units: found.units.map((unit) => ({ path: unit.path, value: unit.value, kept: !known.has(key(unit)) })) };
  };

  return { page, path, jsonPath, within, withinJson, learn, strip };
})
