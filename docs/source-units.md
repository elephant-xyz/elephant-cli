# Source unit paths

A **source unit** is one value a captured county page holds. Its **path** names it. The strip story counts the units
a page has (`work` stage `extracted`) and keeps those that are not boilerplate (`retained`); the mapping story records
the unit each lexicon field came from (`mapped`, `from`). Coverage is mapped ÷ retained, so both must write the same
string for the same unit. This document fixes that string. The lexicon calls these paths `work.source_units`.

One implementation, `assets/units.js`, gives the paths. `elephant-cli units` and `learn-selectors` run it, and county
scripts get it as `require('units')` (or `import units from 'units'`) in `transform` and `package`.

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

A Transform v2 handler need not call these itself: `map(capture, selector, { entity, field })` reads the value and,
under `package --record-work`, writes the `mapped` work records with these paths (README, "Recording what a handler
mapped").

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

## Not covered yet

- XPath strings in scripts: cheerio has no XPath engine, so a script that selects by XPath needs one before its
  selections can be resolved. None of the county scripts read here do.
- Values inside text: a unit is a whole text node or attribute. A script that maps part of one (a regular
  expression over `Owner: JANE DOE`) maps that unit.
