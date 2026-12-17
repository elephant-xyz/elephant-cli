//! Run a Prepare Workflow against a real DOM in a fresh, offline Chrome profile.
mod support;
use serde_json::{json, Value};
use support::browser::{list, Chrome};
use support::Scratch;

fn check(script: &str, expected: Value) {
    let Some(chrome) = Chrome::start() else { return };
    let dir = Scratch::new();
    let ran = list(&dir, script, &["--cdp-url", &chrome.url, "--timeout-ms", "5000"]);
    assert_eq!(ran.code, 0, "{}", ran.stderr);
    assert_eq!(serde_json::from_str::<Value>(&dir.text("rows.jsonl")).unwrap(), expected);
}

#[test]
fn evaluates_string_functions_with_arguments_and_plain_expressions() {
    check(
        r#"
        const value = await page.evaluate('(a, b) => a + b', "owner's ", "name")
        const count = await page.evaluate('2 + 3')
        return [{value, count}]
    "#,
        json!({"value":"owner's name","count":5}),
    );
}

#[test]
fn filling_form_controls_notifies_the_page() {
    check(
        r#"
        await page.evaluate(() => {
            // Obscura shares element constructors and exposes options through selectedIndex.
            delete HTMLSelectElement.prototype.selectedOptions
            window.HTMLSelectElement = HTMLElement
            document.body.innerHTML = '<input><textarea></textarea><select><option>A<option>B</select>'
            window.edits = []
            for (const type of ['input', 'change'])
                document.addEventListener(type, e => window.edits.push(type + ':' + e.target.value))
        })
        await page.fill('input', "O'Brien")
        await page.fill('textarea', 'two\nlines')
        await page.fill('select', 'B')
        return [{edits: await page.evaluate('window.edits')}]
    "#,
        json!({"edits":["input:O'Brien","change:O'Brien","input:two\nlines","change:two\nlines","input:B","change:B"]}),
    );
}

#[test]
fn native_submission_validates_and_preserves_generated_fields_and_submitter() {
    check(
        r#"
        await page.evaluate(() => {
            document.body.innerHTML = '<form><input name=matches disabled><input name=elements type=hidden value=token><input name=parcel required><input name=token type=hidden>' +
                '<button name=action value=search>Search</button></form>'
            const form = document.querySelector('form')
            form.querySelector('[name=token]').value = 'generated'
            window.results = []
            form.addEventListener('invalid', e => results.push('missing ' + e.target.name), true)
            form.addEventListener('change', () => form.querySelector('[name=token]').value += '-updated')
            form.addEventListener('submit', e => {
                e.preventDefault()
                results.push(Object.fromEntries(new FormData(form, e.submitter)))
            })
        })
        await page.submitForm('form')
        await page.submitForm('form', {fields: {parcel: '123'}, submitter: 'button'})
        return [{results: await page.evaluate('window.results')}]
    "#,
        json!({"results":["missing parcel",{"elements":"token","parcel":"123","token":"generated-updated","action":"search"}]}),
    );
}

#[test]
fn an_unavailable_choice_does_not_submit_a_broader_search() {
    check(
        r#"
        await page.evaluate(() => {
            document.body.innerHTML = '<form><select name=kind><option>All<option>Deed</select></form>'
            window.submitted = false
            document.addEventListener('submit', e => { e.preventDefault(); window.submitted = true })
        })
        try {
            await page.submitForm('form', {fields: {kind: 'Mortgage'}})
        } catch (e) {
            if (!e.message.includes('kind')) throw e
            return [{submitted: await page.evaluate('window.submitted')}]
        }
        throw Error('Missing search option was ignored')
    "#,
        json!({"submitted":false}),
    );
}

#[test]
fn a_form_with_unfillable_fields_or_an_unavailable_submitter_does_not_submit() {
    check(
        r#"
        await page.evaluate(() => {
            document.body.innerHTML = '<form><input id=from><input name=date disabled><input name=deeds type=checkbox><button disabled id=off>Search</button></form>'
            window.count = 0
            document.addEventListener('submit', e => { e.preventDefault(); window.count++ })
        })
        for (const key of ['from', 'date', 'deeds', 'absent', '#missing', '#off']) {
            try {
                await page.submitForm('form', key.startsWith('#') ? {submitter: key} : {fields: {[key]: 'x'}})
            } catch (e) {
                if (!e.message.includes(key)) throw e
                continue
            }
            throw Error('Expected an error for ' + key)
        }
        return [{submitted: await page.evaluate('window.count')}]
    "#,
        json!({"submitted":0}),
    );
}

#[test]
fn a_filter_the_browser_clears_or_clamps_is_never_submitted() {
    check(
        r#"
        await page.evaluate(() => {
            document.body.innerHTML = '<form><input type=date name=from><input type=range name=amount max=5></form>'
            window.submitted = false
            document.addEventListener('submit', e => { e.preventDefault(); window.submitted = true })
        })
        for (const [name, value] of [['from', '2026-02-30'], ['amount', '10']]) {
            try {
                await page.submitForm('form', {fields: {[name]: value}})
            } catch (e) {
                if (!e.message.includes(name)) throw e
                continue
            }
            throw Error('The browser changed the filter ' + name)
        }
        return [{submitted: await page.evaluate('window.submitted')}]
    "#,
        json!({"submitted":false}),
    );
}

#[test]
fn a_change_handler_cannot_silently_reset_a_requested_filter() {
    check(
        r#"
        await page.evaluate(() => {
            document.body.innerHTML = '<form><input name=q><input name=date></form>'
            const form = document.querySelector('form')
            form.onchange = e => {
                if (e.target.name !== 'date') return
                if (e.target.value === '2025') form.elements.q.value = ''
                else form.elements.q.type = 'checkbox'
            }
            window.submitted = false
            form.onsubmit = e => { e.preventDefault(); window.submitted = true }
        })
        for (const date of ['2025', '2026']) {
            try {
                await page.submitForm('form', {fields: {q: 'parcel', date}})
            } catch (e) {
                if (!e.message.includes('q')) throw e
                continue
            }
            throw Error('A changed filter reached submission')
        }
        return [{submitted: await page.evaluate('window.submitted')}]
    "#,
        json!({"submitted":false}),
    );
}

#[test]
fn a_missing_identifier_cannot_be_serialized_away_before_submission() {
    check(
        r#"
        await page.evaluate(() => {
            document.body.innerHTML = '<form><input name=parcel value=old></form>'
            window.submitted = false
            document.addEventListener('submit', e => { e.preventDefault(); window.submitted = true })
        })
        const input = {}
        for (const value of [input.request_identifier, null, NaN, {}, []]) {
            for (const action of [
                () => page.submitForm('form', { fields: { parcel: value } }),
                () => page.fill('input', value),
            ]) {
                try { await action() } catch (e) {
                    if (!e.message.includes('value')) throw e
                    continue
                }
                throw Error('Expected an invalid field value error')
            }
        }
        return [await page.evaluate(() => ({submitted: window.submitted, parcel: document.querySelector('input').value}))]
    "#,
        json!({"submitted":false,"parcel":"old"}),
    );
}

#[test]
fn a_multi_select_cannot_submit_additional_document_types() {
    check(
        r#"
        await page.evaluate(() => {
            document.body.innerHTML = '<form><select multiple name=kind><option>Deed<option>Mortgage</select></form>'
            const select = document.querySelector('select')
            select.onchange = () => { select.options[1].selected = true }
            window.submitted = false
            document.addEventListener('submit', e => { e.preventDefault(); window.submitted = true })
        })
        try {
            await page.submitForm('form', {fields: {kind: 'Deed'}})
        } catch (e) {
            if (!e.message.includes('kind')) throw e
            return [{submitted: await page.evaluate('window.submitted')}]
        }
        throw Error('Unexpected additional document type')
    "#,
        json!({"submitted":false}),
    );
}
