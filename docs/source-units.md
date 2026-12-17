# Source unit paths

A **source unit** is one value a captured county page holds. Its **path** names it. The strip story counts the units
a page has (extracted) and keeps those that are not boilerplate (retained); the mapping story records the unit each
lexicon field came from (mapped). Coverage is the share of retained paths that were mapped, so both must write the same string for the same unit.
This document fixes that string.

One implementation, `assets/units.js`, gives the paths. `elephant-cli units` and `learn-selectors` run it, and transform
handlers get it as `require('units')` (or `import units from 'units'`).

## HTML: absolute, indexed XPath

The page is parsed by the cheerio built into the CLI, which follows the HTML5 parsing rules browsers use: it adds the
`html`, `head` and `body` a page leaves out and the `tbody` of a table written without one. Paths are XPath over that
tree, so `document.evaluate(path, document)` in a browser finds the same node.

- Every step is indexed, starting at 1, among the siblings of the same name: `/html[1]/body[1]/table[2]/tbody[1]/tr[3]/td[2]`.
  `[1]` is never left out, so adding a sibling later does not change how an earlier path is written.
- A text unit ends in `text()[n]`: the n-th text node of its element, counting every text node, blank or not, as
  XPath does. A comment splits text into two nodes: `<p>a<!-- -->b</p>` has `text()[1]` = `a` and `text()[2]` = `b`.
- An attribute unit ends in `/@name`: `/html[1]/body[1]/a[1]/@href`.
- Element names are lower case, as the parser gives them.

Which nodes are units:

- Each text node whose text, with runs of white space (including `&nbsp;`) made one space and the ends trimmed, is
  not empty. That squeezed text is the unit's value.
- The attributes `href`, `src`, `value`, `alt` and `title` when not empty: content, not layout. The `value` of an
  `<input type="hidden">` is form state (`__VIEWSTATE`), not a unit.
- Not text inside `script`, `style`, `noscript` or `template`, and not comments.

## JSON: JSONPath from the root

- `$` is the root; `.key` names a key that is a JavaScript identifier, `['key']` any other (`\` and `'` escaped with a
  backslash); `[n]` is an array index from 0: `$.owners[0].name`, `$.valuations[0].details['cost-local'].value`.
- Units are the scalar leaves: strings, numbers and booleans. `null` and `""` hold no value and are not units;
  neither are empty arrays and objects.
- Keys are visited in the order JavaScript gives them: integer-like keys (`"2"`) first, in ascending order, then the
  others as written.

## Determinism

The same page bytes always give the same paths in the same order (document order for HTML, key order above for
JSON): there is no randomness, clock or network in the function, and the tests run every fixture twice.

## Resolving what a script selected (mapping story)

A county script selects with cheerio (CSS selectors) or walks parsed JSON. It turns that into paths with:

- `units.within($('td.owner'))`: the paths of every unit at or under the selection, in document order;
- `units.path(node)` / `units.path(node, 'href')`: the path of one element or text node, or of one of its attributes;
- `units.jsonPath(['owners', 0, 'name'])`: `$.owners[0].name`.

- `units.withinJson(page, ['owners', 0])`: the paths of every unit at or under those keys of a parsed JSON page.

These are the functions `units` uses, so a mapped path equals the listed path whenever the script parsed the page
with `cheerio.load(html)` and the default options, as county scripts do. Parsing with `xml: true`, or as a fragment
(`load(html, null, false)`), gives another tree and other paths.

## Boilerplate: parts and selector sets

`learn-selectors` reads sample pages of one county. A **part** is a unit path together with its value; it is learned
when it appears identically on at least the threshold share of the samples. A page strips a unit only when it has a
learned part's path *and* value, so a value that differs at a learned path is kept.

- HTML: threshold 0.9 by default.
- JSON: every sample (threshold 1), always. A value most records share, such as `homestead: false`, is still data.

The selector set is the JSON file it writes: `{ "kind", "samples", "threshold", "parts": [{ "path", "value" }] }`.

## Work ledgers

`transform --embed-captures` lists the units of each HTML and JSON capture and keeps all of them by default.
For HTML and JSON captures, the same content check as `map` and `units` chooses the parser. After leading
whitespace, `{` or `[` starts JSON. Other input, including a bare scalar, is read as HTML. A capture
classified as plain text (including an unknown extension) is considered only if it starts with `<`, `{`
or `[` after whitespace. Other formats such as PDF, CSV and XML have no extractor.

A CSS `map` reads only text, so content
attributes count toward extraction but do not get credit for a text read. For JSON, use an array of keys
and zero-based indices. Selecting an object or array maps the whole subtree.

A handler that already strips boilerplate can supply its results with the existing strip records. For example,
given the `parts` of a selector set for the capture named `account`, run this inside the handler with a unique
numeric suffix per capture. An empty retained list means the strip kept nothing.

```js
const { units } = require('units').strip(await readCapture('account'), parts);
for (const stage of ['extracted', 'retained']) {
  const from = `strip_work_${stage}_1`;
  const source_units = units.filter(u => stage === 'extracted' || u.kept).map(u => u.path);
  await writeJson(from, { stage, source_units });
  await writeRelationship({
    type: 'work_has_source_document', name: `rel_${from}`, from, to: input.capture_documents.account,
  });
}
```

The CLI folds those records into the ledger and omits the intermediate files. Extracted paths must exist
in the capture. Retained paths must be extracted. A read of a stripped path increases `mapped` and leaves
`mapped_retained` unchanged.

In version 1, concatenate keys from the root of `paths` to each terminal. A terminal of `1` means retained,
`0` means stripped, and `null` means mapped but absent from the supplied extracted list. An empty key marks
a path ending at a branch. An array `[n]` expands to `shapes[n]` at that prefix. In keys, `{{` represents
a literal opening brace and `{1,4:7}` expands to 1, 4, 5 and 6. Expand successive groups in all combinations.
Sort the resulting paths by UTF-8 bytes for the zero-based IDs in `labels`.

## Not covered yet

- XPath strings in scripts: cheerio has no XPath engine, so a script that selects by XPath needs one before its
  selections can be resolved. None of the county scripts read here do.
- Values inside text: a unit is a whole text node or attribute. A script that maps part of one (a regular
  expression over `Owner: JANE DOE`) maps that unit.
