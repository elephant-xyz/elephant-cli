//! One tab in a browser session owned by the caller. Close only a tab we created.
use crate::{browser::Browser, Fail};
use cid::multibase::Base;
use serde_json::{json, Value};
use std::time::Instant;

pub struct Page {
    browser: Browser,
    target: String,
    owned: bool,
    bidi: bool,
}

impl Page {
    pub fn connect(endpoint: &str, bidi: bool, target: Option<&str>, deadline: Instant) -> Result<Self, Fail> {
        let mut browser = Browser::connect(endpoint, deadline)?;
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
            page.browser.call("Network.enable", json!({}))?;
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

    pub fn frames(&mut self, since: u64, remaining: Option<u64>) -> Result<Value, Fail> {
        if self.bidi {
            return Err("WebSocket frames require CDP and are unsupported over BiDi".into());
        }
        self.browser.within(remaining, |browser| browser.frames(since))
    }

    pub fn screenshot(&mut self) -> Result<Value, Fail> {
        let reply = if self.bidi {
            self.browser.call("browsingContext.captureScreenshot", json!({"context":self.target}))?
        } else {
            self.browser.call("Page.captureScreenshot", json!({"format":"png"}))?
        };
        Ok(json!(reply["data"].as_str().ok_or("missing PNG screenshot")?))
    }

    pub fn goto(&mut self, url: &str, timeout: Option<u64>) -> Result<Value, Fail> {
        self.browser.within(timeout, |browser| {
            if self.bidi {
                return Self::bidi(browser, &self.target, url);
            }
            Self::cdp(browser, url)
        })
    }

    fn bidi(browser: &mut Browser, target: &str, url: &str) -> Result<Value, Fail> {
        let subscription = browser.call(
            "session.subscribe",
            json!({"events":["network.responseStarted","network.responseCompleted"],"contexts":[target]}),
        )?;
        let collector = browser.call(
            "network.addDataCollector",
            json!({"dataTypes":["response"],"maxEncodedDataSize":64 << 20,"contexts":[target]}),
        );
        let result = (|| {
            let Some(doc) = browser.bidi_navigate(target, url)? else { return Ok(Value::Null) };
            Self::document(&doc["response"], || {
                let id = collector.as_ref().map_err(|e| format!("BiDi response body unavailable: {e}"))?;
                let result = browser.call(
                    "network.getData",
                    json!({"dataType":"response", "request":doc["request"]["request"],"collector":id["collector"]}),
                )?;
                let bytes = &result["bytes"];
                let body = bytes["value"].as_str().ok_or("missing BiDi document body")?;
                Ok(if bytes["type"] == "base64" { body.to_owned() } else { Base::Base64Pad.encode(body) })
            })
        })();
        // A rate limit ends the workflow. Send both cleanup commands without
        // letting a stalled acknowledgement consume the remaining deadline.
        let release = if result.as_ref().is_ok_and(|r| r["status"] == 429) { Browser::send } else { Browser::call };
        if let Ok(id) = collector {
            let _ = release(browser, "network.removeDataCollector", json!({"collector":id["collector"]}));
        }
        let _ = release(browser, "session.unsubscribe", json!({"subscriptions":[subscription["subscription"]]}));
        result
    }

    fn cdp(browser: &mut Browser, url: &str) -> Result<Value, Fail> {
        let Some(doc) = browser.navigate(url)? else { return Ok(Value::Null) };
        Self::document(&doc["response"], || {
            let result = browser.call("Network.getResponseBody", json!({"requestId":doc["requestId"]}))?;
            let body = result["body"].as_str().ok_or("missing document body")?;
            Ok(if result["base64Encoded"] == true { body.to_owned() } else { Base::Base64Pad.encode(body) })
        })
    }

    // Some browsers expose headers but cannot retain the response body. Existing
    // navigation-only handlers must still be able to work with the live document.
    fn document(reply: &Value, read: impl FnOnce() -> Result<String, Fail>) -> Result<Value, Fail> {
        let mut headers = serde_json::Map::new();
        if let Some(fields) = reply["headers"].as_object() {
            for (name, value) in fields {
                headers.insert(name.to_ascii_lowercase(), value.clone());
            }
        }
        for field in reply["headers"].as_array().into_iter().flatten() {
            if let Some(name) = field["name"].as_str() {
                headers.insert(name.to_ascii_lowercase(), field["value"]["value"].clone());
            }
        }
        let status = reply["status"].as_f64().ok_or("missing document status")? as u16;
        let mut result = json!({"url":reply["url"],"status":status,"headers":headers});
        if matches!(status, 204 | 205) {
            result["encoded"] = json!("");
        } else if status != 429 {
            match read() {
                Ok(bytes) => result["encoded"] = Value::String(bytes),
                Err(error) => result["bodyError"] = json!(error.to_string()),
            }
        }
        Ok(result)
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
