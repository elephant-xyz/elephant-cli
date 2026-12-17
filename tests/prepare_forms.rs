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
            document.body.innerHTML = '<form><input name=parcel required><input name=token type=hidden>' +
                '<button name=action value=search>Search</button></form>'
            const form = document.querySelector('form')
            form.elements.token.value = 'generated'
            window.results = []
            form.addEventListener('invalid', e => results.push('missing ' + e.target.name), true)
            form.addEventListener('change', () => form.elements.token.value += '-updated')
            form.addEventListener('submit', e => {
                e.preventDefault()
                results.push(Object.fromEntries(new FormData(form, e.submitter)))
            })
        })
        await page.submitForm('form')
        await page.submitForm('form', {fields: {parcel: '123'}, submitter: 'button'})
        return [{results: await page.evaluate('window.results')}]
    "#,
        json!({"results":["missing parcel",{"parcel":"123","token":"generated-updated","action":"search"}]}),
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
fn an_invalid_date_filter_cannot_turn_into_an_unbounded_search() {
    check(
        r#"
        await page.evaluate(() => {
            document.body.innerHTML = '<form><input type=date name=from></form>'
            window.submitted = false
            document.addEventListener('submit', e => { e.preventDefault(); window.submitted = true })
        })
        try {
            await page.submitForm('form', {fields: {from: '2026-02-30'}})
        } catch (e) {
            if (!e.message.includes('from')) throw e
            return [{submitted: await page.evaluate('window.submitted')}]
        }
        throw Error('The browser cleared an invalid date without reporting it')
    "#,
        json!({"submitted":false}),
    );
}
