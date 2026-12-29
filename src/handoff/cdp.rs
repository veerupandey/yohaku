use crate::session::http_fast;
use anyhow::{bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::{net::TcpStream, time::{Duration, Instant}};
use tungstenite::{connect, Message};

const SELECT_GUARD_JS: &str = "(()=>{if(window.__yhSelGuard)return;window.__yhSelGuard=1;const isSel=e=>e.target&&e.target.closest&&e.target.closest('select:not([multiple])');document.addEventListener('mousedown',e=>{const s=isSel(e);if(s&&s.size<=1)e.preventDefault();},true);document.addEventListener('keydown',e=>{const s=isSel(e);if(s&&s.size<=1&&[' ','ArrowDown','ArrowUp','Enter'].includes(e.key))e.preventDefault();},true);})();";

pub(super) struct CdpTab {
    http_base: String,
    target_id: String,
    ws: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>,
    seq: u64,
    last_alert: Option<(Instant, String)>,
}

impl CdpTab {
    fn list_pages(base: &str) -> Result<Vec<Value>> {
        let pages: Vec<Value> = http_fast().get(format!("{base}/json/list")).send().context("query Chrome CDP /json/list")?.json()?;
        Ok(pages.into_iter().filter(|p| p["type"].as_str() == Some("page") && p["webSocketDebuggerUrl"].is_string()).collect())
    }

    pub(super) fn connect(http_base: &str, filter: Option<&str>) -> Result<Self> {
        let (base, pages) = (http_base.trim_end_matches('/'), Self::list_pages(http_base.trim_end_matches('/'))?);
        let q = filter.map(str::trim).filter(|s| !s.is_empty()).map(str::to_ascii_lowercase);
        let page = match q.as_deref() {
            Some(f) => pages.iter().find(|p| p["id"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(f)) || p["url"].as_str().is_some_and(|s| s.to_ascii_lowercase().contains(f)) || p["title"].as_str().is_some_and(|s| s.to_ascii_lowercase().contains(f)))
                .with_context(|| format!("requested Chrome tab '{f}' not found"))?,
            None => pages.iter().find(|p| p["url"].as_str().is_some_and(|u| u.starts_with("http"))).or_else(|| pages.first()).context("no debuggable Chrome tab found")?,
        };
        let target_id = page["id"].as_str().unwrap_or("").to_owned();
        if !target_id.is_empty() { let _ = http_fast().get(format!("{base}/json/activate/{target_id}")).send(); }
        let (mut ws, _) = connect(page["webSocketDebuggerUrl"].as_str().context("missing webSocketDebuggerUrl")?).context("connect CDP WebSocket")?;
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_mut() { let _ = s.set_read_timeout(Some(Duration::from_secs(4))); }
        let mut tab = Self { http_base: base.to_owned(), target_id, ws, seq: 0, last_alert: None };
        tab.init_session()?;
        Ok(tab)
    }

    fn init_session(&mut self) -> Result<()> {
        let _ = self.call("Page.bringToFront", &json!({}));
        let _ = self.call("Emulation.setFocusEmulationEnabled", &json!({"enabled": true}));
        self.call("Page.getLayoutMetrics", &json!({})).with_context(|| {
            format!("CDP tab '{}' renderer is unresponsive (hung/blocked) — reopen its URL in a new tab and close the hung tab", self.target_id)
        })?;
        let _ = self.call("Page.enable", &json!({}));
        let _ = self.call("Page.addScriptToEvaluateOnNewDocument", &json!({"source": SELECT_GUARD_JS}));
        let _ = self.call("Runtime.evaluate", &json!({"expression": SELECT_GUARD_JS}));
        Ok(())
    }

    fn reconnect_same_target(&mut self) -> Result<()> {
        let base = self.http_base.clone();
        let tid = self.target_id.clone();
        let pages = Self::list_pages(&base)?;
        let page = pages.iter().find(|p| p["id"].as_str() == Some(tid.as_str()))
            .with_context(|| format!("CDP tab '{tid}' is no longer open; select a tab explicitly before retrying"))?;
        let (mut ws, _) = connect(page["webSocketDebuggerUrl"].as_str().context("missing webSocketDebuggerUrl")?).context("reconnect CDP WebSocket")?;
        if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_mut() { let _ = s.set_read_timeout(Some(Duration::from_secs(4))); }
        self.ws = ws;
        self.init_session()?;
        Ok(())
    }
    pub(super) fn target_id(&self) -> &str { &self.target_id }
    pub(super) fn connect_tab(&mut self, filter: Option<&str>) -> Result<()> { *self = Self::connect(&self.http_base, filter)?; Ok(()) }
    fn with_retry<T>(&mut self, f: impl Fn(&mut Self) -> Result<T>) -> Result<T> {
        f(self).or_else(|_| { self.reconnect_same_target()?; f(self) })
    }

    pub(super) fn tabs_json(&self) -> Result<Value> {
        let tabs: Vec<Value> = Self::list_pages(&self.http_base)?.into_iter().map(|p| json!({"id": p["id"], "title": p["title"].as_str().filter(|s| !s.is_empty()).or(p["url"].as_str()).unwrap_or("Tab"), "url": p["url"]})).collect();
        Ok(json!({"active": self.target_id, "tabs": tabs}))
    }

    pub(super) fn active_alert(&mut self) -> Option<&str> {
        if self.last_alert.as_ref().is_some_and(|(t, _)| t.elapsed() > Duration::from_secs(8)) { self.last_alert = None; }
        self.last_alert.as_ref().map(|(_, s)| s.as_str())
    }

    pub(super) fn call(&mut self, method: &str, params: &Value) -> Result<Value> {
        self.seq += 1;
        let id = self.seq;
        self.ws.send(Message::Text(json!({"id": id, "method": method, "params": params}).to_string().into()))?;
        loop {
            match self.ws.read()? {
                Message::Text(txt) => {
                    let msg: Value = serde_json::from_str(&txt)?;
                    if msg["method"].as_str() == Some("Page.javascriptDialogOpening") {
                        let accept = msg["params"]["type"].as_str() == Some("alert");
                        let _ = self.ws.send(Message::Text(json!({"id": 0, "method": "Page.handleJavaScriptDialog", "params": {"accept": accept}}).to_string().into()));
                        if let Some(m) = msg["params"]["message"].as_str().filter(|s| !s.trim().is_empty()) {
                            let clean: String = m.chars().map(|c| if c.is_ascii_graphic() || c == ' ' { c } else { ' ' }).take(160).collect();
                            self.last_alert = Some((Instant::now(), clean.trim().to_owned()));
                        }
                        continue;
                    }
                    if msg["id"].as_u64() == Some(id) { if !msg["error"].is_null() { bail!("CDP error: {}", msg["error"]); } return Ok(msg["result"].clone()); }
                }
                Message::Ping(p) => { let _ = self.ws.send(Message::Pong(p)); }
                Message::Close(_) => bail!("CDP WebSocket closed"),
                _ => {}
            }
        }
    }

    pub(super) fn screenshot(&mut self) -> Result<(f64, f64, Vec<u8>)> {
        self.with_retry(|s| {
            let m = s.call("Page.getLayoutMetrics", &json!({}))?;
            let vv = &m["cssVisualViewport"];
            let w = vv["clientWidth"].as_f64().filter(|&v| v > 0.0).or_else(|| m["cssLayoutViewport"]["clientWidth"].as_f64()).unwrap_or(1280.0);
            let h = vv["clientHeight"].as_f64().filter(|&v| v > 0.0).or_else(|| m["cssLayoutViewport"]["clientHeight"].as_f64()).unwrap_or(800.0);
            let shot = s.call("Page.captureScreenshot", &json!({"format": "jpeg", "quality": 70, "fromSurface": true, "clip": {"x": vv["pageX"].as_f64().unwrap_or(0.0), "y": vv["pageY"].as_f64().unwrap_or(0.0), "width": w, "height": h, "scale": 1}}))?;
            Ok((w, h, base64::engine::general_purpose::STANDARD.decode(shot["data"].as_str().unwrap_or("")).context("decode CDP screenshot")?))
        })
    }

    fn hit_select(&mut self, x: f64, y: f64) -> Result<Option<Value>> {
        if !x.is_finite() || !y.is_finite() { bail!("invalid pointer coordinates"); }
        let expr = format!(
            "((x,y)=>{{let d=document,el=null;for(let i=0;i<6;i++){{el=d.elementFromPoint(x,y);if(!el)return null;while(el.shadowRoot){{const n=el.shadowRoot.elementFromPoint(x,y);if(!n||n===el)break;el=n;}}if(el.tagName==='IFRAME'){{let cd=null;try{{cd=el.contentDocument;}}catch{{}}if(cd){{const r=el.getBoundingClientRect();x-=r.left;y-=r.top;d=cd;continue;}}}}break;}}const s=el&&el.closest?el.closest('select'):null;if(!s||s.disabled||s.multiple||s.size>1)return null;window.__yhSel=s;return {{selected:s.selectedIndex,options:Array.from(s.options).map((o,i)=>({{i,l:o.text.trim(),d:!!o.disabled}}))}};}})({x},{y})"
        );
        let val = self.call("Runtime.evaluate", &json!({"expression": expr, "returnByValue": true}))?;
        if !val["exceptionDetails"].is_null() { bail!("CDP select hit-test exception: {}", val["exceptionDetails"]); }
        let sel = val.pointer("/result/value").cloned().unwrap_or(Value::Null);
        Ok(sel.get("options").and_then(Value::as_array).is_some().then_some(sel))
    }

    fn apply_select(&mut self, idx: i64) -> Result<()> {
        let expr = format!(
            "((i)=>{{const s=window.__yhSel;if(!s||i<0||i>=s.options.length||s.options[i].disabled)return false;const d=Object.getOwnPropertyDescriptor(s.ownerDocument.defaultView.HTMLSelectElement.prototype,'value');if(d&&d.set)d.set.call(s,s.options[i].value);s.selectedIndex=i;s.dispatchEvent(new Event('input',{{bubbles:true,composed:true}}));s.dispatchEvent(new Event('change',{{bubbles:true,composed:true}}));s.blur();return true;}})({idx})"
        );
        let val = self.call("Runtime.evaluate", &json!({"expression": expr, "returnByValue": true}))?;
        if !val["exceptionDetails"].is_null() { bail!("CDP select exception: {}", val["exceptionDetails"]); }
        if val.pointer("/result/value").and_then(Value::as_bool) != Some(true) { bail!("select option {idx} could not be applied"); }
        Ok(())
    }

    pub(super) fn dispatch_input(&mut self, ev: &Value) -> Result<Option<Value>> {
        // Mutation fence: never blindly replay mutating input after ambiguous transport delivery or onto a different tab.
        let (x, y) = (ev["x"].as_f64().unwrap_or(0.0), ev["y"].as_f64().unwrap_or(0.0));
        let m = |s: &mut Self, p: &Value| s.call("Input.dispatchMouseEvent", p).map(|_| ());
        match ev["kind"].as_str() {
            Some("click" | "down") => {
                if let Some(sel) = self.hit_select(x, y)? { return Ok(Some(sel)); }
                m(self, &json!({"type": "mouseMoved", "x": x, "y": y, "buttons": 0}))?;
                m(self, &json!({"type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1}))?;
                if ev["kind"].as_str() == Some("click") { m(self, &json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 1}))?; }
            }
            Some("select") => {
                let idx = ev["index"].as_i64().context("missing select index")?;
                self.apply_select(idx)?;
            }
            Some("move") => m(self, &json!({"type": "mouseMoved", "x": x, "y": y, "buttons": ev["buttons"].as_i64().unwrap_or(0)}))?,
            Some("up") => m(self, &json!({"type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 1}))?,
            Some("wheel") => m(self, &json!({"type": "mouseWheel", "x": x, "y": y, "deltaX": ev["dx"].as_f64().unwrap_or(0.0), "deltaY": ev["dy"].as_f64().unwrap_or(0.0)}))?,
            Some("resize") => {
                let (w, h) = (ev["w"].as_i64().unwrap_or(1280).clamp(320, 1600), ev["h"].as_i64().unwrap_or(800).clamp(320, 1200));
                self.call("Emulation.setDeviceMetricsOverride", &json!({"width": w, "height": h, "deviceScaleFactor": 1, "mobile": ev["mobile"].as_bool().unwrap_or(false)}))?;
            }
            Some("text") => if let Some(t) = ev["text"].as_str() { self.call("Input.insertText", &json!({"text": t}))?; },
            Some("key") => if let Some(k) = ev["key"].as_str() {
                let vk = match k { "Backspace" => 8, "Tab" => 9, "Enter" => 13, "Escape" => 27, "PageUp" => 33, "PageDown" => 34, "End" => 35, "Home" => 36, "ArrowLeft" => 37, "ArrowUp" => 38, "ArrowRight" => 39, "ArrowDown" => 40, "Delete" => 46, _ => 0 };
                for t in ["keyDown", "keyUp"] {
                    let mut p = json!({"type": t, "key": k, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk});
                    if t == "keyDown" && k == "Enter" { p["text"] = json!("\r"); }
                    self.call("Input.dispatchKeyEvent", &p)?;
                }
            },
            _ => {}
        }
        Ok(None)
    }
}
