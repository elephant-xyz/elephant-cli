//! One tab in a browser session owned by the caller. Close only a tab we created.
use crate::{browser::Browser, Fail};
use serde_json::{json, Value};
use std::time::Instant;

pub struct Page {
    browser: Browser,
    target: String,
    owned: bool,
    bidi: bool,
}

impl Page {
    pub fn connect(cdp: Option<&str>, bidi: Option<&str>, target: Option<&str>, deadline: Instant) -> Result<Self, Fail> {
        if target == Some("") {
            return Err("empty --target-id".into());
        }
        let mut browser = Browser::connect(cdp.or(bidi).ok_or("missing browser endpoint")?, deadline)?;
        let bidi = bidi.is_some();
        let owned = target.is_none();
        let target = match target {
            Some(id) => id.to_owned(),
            None => {
                let (created, key) = match bidi {
                    true => (browser.call("browsingContext.create", json!({"type": "tab"}))?, "context"),
                    false => (browser.call("Target.createTarget", json!({"url": "about:blank"}))?, "targetId"),
                };
                created[key].as_str().filter(|id| !id.is_empty()).ok_or("missing browser target")?.to_owned()
            }
        };
        let mut page = Self { browser, target, owned, bidi };
        if !bidi {
            page.browser.attach(&page.target)?;
        }
        Ok(page)
    }

    pub fn evaluate(&mut self, expression: &str) -> Result<Value, Fail> {
        if !self.bidi {
            return self.browser.evaluate(expression);
        }
        // BiDi encodes nested values as tagged RemoteValues. Return JSON text so
        // the handler sees the same ordinary objects and arrays as with CDP.
        let expression = format!("(async () => JSON.stringify((await ({expression})) ?? null))()");
        let reply = self.browser.call(
            "script.evaluate",
            json!({
                "expression": expression, "target": {"context":self.target}, "awaitPromise": true
            }),
        )?;
        if reply["type"] == "exception" {
            return Err(reply["exceptionDetails"]["text"].as_str().unwrap_or("BiDi evaluation failed").to_owned().into());
        }
        Ok(serde_json::from_str(reply["result"]["value"].as_str().ok_or("missing BiDi evaluation result")?)?)
    }

    pub fn goto(&mut self, url: &str) -> Result<(), Fail> {
        if self.bidi {
            self.browser.call("browsingContext.navigate", json!({"context":self.target, "url":url, "wait":"complete"}))?;
            return Ok(());
        }
        self.browser.navigate(url)
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        let _ = match self.bidi {
            true => self.browser.call("browsingContext.close", json!({"context":self.target})),
            false => self.browser.close_target(&self.target),
        };
    }
}
