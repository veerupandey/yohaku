use crate::session::{env_parse, env_str, http_fast};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

pub(super) struct Exposure {
    pub(super) base_url: String,
    pub(super) tailscale_port: Option<u16>,
    pub(super) cloudflared: Option<Child>,
}

impl Exposure {
    fn local(base_url: String) -> Self { Self { base_url, tailscale_port: None, cloudflared: None } }
    pub(super) fn is_alive(&mut self) -> bool { self.cloudflared.as_mut().is_none_or(|c| c.try_wait().ok().flatten().is_none()) }
}

impl Drop for Exposure {
    fn drop(&mut self) {
        if let Some(p) = self.tailscale_port { let _ = Command::new("tailscale").args(["serve", &format!("--https={p}"), "off"]).stdout(Stdio::null()).stderr(Stdio::null()).status(); }
        if let Some(mut c) = self.cloudflared.take() { let _ = c.kill(); let _ = c.wait(); }
    }
}

pub(super) fn expose_url(port: u16, local_only: bool) -> Exposure {
    let local = format!("http://127.0.0.1:{port}");
    if local_only || env_str("YOHAKU_NO_TUNNEL").is_some() { return Exposure::local(local); }
    if let Some(public) = env_str("YOHAKU_PUBLIC_URL") { return Exposure::local(public.trim_end_matches('/').to_owned()); }
    let ts_port = env_parse("YOHAKU_TAILSCALE_PORT", 8443u16).max(1);
    if let Some(out) = Command::new("tailscale").args(["status", "--json"]).output().ok().filter(|o| o.status.success()) {
        if let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) {
            let dns = val["Self"]["DNSName"].as_str().map_or("", |s| s.trim_end_matches('.'));
            if val["BackendState"].as_str() == Some("Running") && !dns.is_empty()
                && Command::new("tailscale").args(["serve", "--bg", &format!("--https={ts_port}"), &local]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
            {
                return Exposure { base_url: format!("https://{dns}:{ts_port}"), tailscale_port: Some(ts_port), cloudflared: None };
            }
        }
    }
    if let Ok(mut child) = Command::new("cloudflared").args(["tunnel", "--no-autoupdate", "--url", &local]).stdout(Stdio::null()).stderr(Stdio::piped()).spawn() {
        if let Some(stderr) = child.stderr.take() {
            let ((url_tx, url_rx), (reg_tx, reg_rx)) = (mpsc::channel(), mpsc::channel());
            thread::spawn(move || {
                let (mut got_url, mut got_reg) = (false, false);
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if !got_url { if let Some(u) = extract_trycloudflare(&line) { let _ = url_tx.send(u); got_url = true; } }
                    if !got_reg && line.contains("Registered tunnel connection") { let _ = reg_tx.send(()); got_reg = true; }
                }
            });
            if let Ok(url) = url_rx.recv_timeout(Duration::from_secs(12)) {
                let _ = reg_rx.recv_timeout(Duration::from_secs(8));
                let (health, deadline) = (format!("{}/_health", url.trim_end_matches('/')), Instant::now() + Duration::from_secs(30));
                while Instant::now() < deadline {
                    if child.try_wait().ok().flatten().is_some() { break; }
                    if http_fast().get(&health).send().ok().is_some_and(|r| r.status().is_success() && r.text().is_ok_and(|t| t.trim() == "ok")) {
                        return Exposure { base_url: url, tailscale_port: None, cloudflared: Some(child) };
                    }
                    thread::sleep(Duration::from_millis(600));
                }
                if child.try_wait().ok().flatten().is_none() { return Exposure { base_url: url, tailscale_port: None, cloudflared: Some(child) }; }
            }
        }
        let _ = child.kill(); let _ = child.wait();
    }
    Exposure::local(local)
}

fn extract_trycloudflare(line: &str) -> Option<String> {
    let rest = &line[line.find("https://")?..];
    let candidate = &rest[..rest.find(|c: char| c.is_whitespace() || matches!(c, '|' | '"' | '\'')).unwrap_or(rest.len())];
    candidate.contains(".trycloudflare.com").then(|| candidate.trim_end_matches('/').to_owned())
}

pub(super) fn secret_page_html(name: &str, token: &str) -> String {
    format!(r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Yohaku Secret Handoff</title><style>body{{font-family:-apple-system,system-ui,sans-serif;background:#0f1115;color:#eef1f6;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;padding:16px}}.card{{background:#181c24;border:1px solid #2a3040;border-radius:14px;padding:24px;width:100%;max-width:400px;box-sizing:border-box}}h2{{margin:0 0 8px;font-size:18px}}p{{margin:0 0 18px;color:#9aa4b5;font-size:14px}}code{{background:#232938;padding:2px 6px;border-radius:6px;color:#8cc8ff}}input,button{{width:100%;box-sizing:border-box;padding:12px;border-radius:10px;font-size:16px}}input{{border:1px solid #353d52;background:#0f1218;color:#fff;margin-bottom:14px}}button{{border:0;background:#3b82f6;color:#fff;font-weight:600;cursor:pointer}}#msg{{margin-top:14px;font-size:14px;color:#6ee7b7}}</style></head><body><div class="card"><h2>One-Time Secret Drop</h2><p>Value for <code>YOHAKU_SECRET_{name}</code> (saves locally, never touches Telegram/LLM).</p><form id="f"><input id="v" type="password" autocomplete="off" placeholder="Secret value" required autofocus><button type="submit">Save &amp; Burn Link</button></form><div id="msg"></div></div><script>f.onsubmit=async e=>{{e.preventDefault();f.querySelector('button').disabled=true;const r=await fetch('/{token}',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{value:v.value}})}});v.value='';msg.textContent=r.ok?'Saved. Link burned.':'Failed to save.';}};</script></body></html>"#)
}

pub(super) fn ask_page_html(question: &str, options: &[String], token: &str) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;");
    let btns: String = options.iter().enumerate().map(|(i, o)| format!(r#"<button type="button" data-idx="{i}">{}</button>"#, esc(o))).collect();
    let opts_json = serde_json::to_string(options).unwrap_or_else(|_| "[]".into()).replace('<', "\\u003c").replace('>', "\\u003e");
    format!(r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Yohaku Decision</title><style>body{{font-family:-apple-system,system-ui,sans-serif;background:#0f1115;color:#eef1f6;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;padding:16px}}.card{{background:#181c24;border:1px solid #2a3040;border-radius:14px;padding:24px;width:100%;max-width:420px;box-sizing:border-box}}h2{{margin:0 0 12px;font-size:18px}}p{{margin:0 0 18px;color:#cbd5e1;font-size:15px;white-space:pre-wrap}}.opts{{display:flex;flex-direction:column;gap:10px}}button{{width:100%;padding:12px;border:0;border-radius:10px;background:#3b82f6;color:#fff;font-size:15px;font-weight:600;cursor:pointer}}button:disabled{{opacity:.5}}#msg{{margin-top:14px;font-size:14px;color:#6ee7b7}}</style></head><body><div class="card"><h2>Yohaku Decision</h2><p>{}</p><div class="opts">{btns}</div><div id="msg"></div></div><script>const OPTS={opts_json};document.querySelectorAll('button[data-idx]').forEach(b=>b.addEventListener('click',async()=>{{const c=OPTS[+b.dataset.idx];document.querySelectorAll('button').forEach(x=>x.disabled=true);const r=await fetch('/{token}',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{choice:c}})}});msg.textContent=r.ok?'Recorded: '+c:'Expired or already answered.';}}));</script></body></html>"#, esc(question))
}

pub(super) fn browser_page_html(token: &str) -> String {
    format!(r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1"><title>Yohaku Live Browser Handoff</title><style>*{{box-sizing:border-box}}html,body{{height:100%;margin:0;overflow:hidden;background:#0f1115;color:#eef1f6;font-family:-apple-system,system-ui,sans-serif;overscroll-behavior:none}}body{{display:flex;flex-direction:column;padding:6px;gap:6px}}.bar{{display:flex;gap:6px;width:100%;flex-wrap:wrap;align-items:center;flex:none}}select,input{{padding:7px 10px;border-radius:8px;border:1px solid #353d52;background:#181c24;color:#fff;font-size:14px}}#tabs{{max-width:260px}}#txt{{flex:1;min-width:120px}}#err{{display:none;color:#f87171;font-size:13px;font-weight:600}}button{{padding:7px 11px;border:0;border-radius:8px;background:#3b82f6;color:#fff;font-weight:600;cursor:pointer;font-size:14px}}button.done{{background:#10b981}}button.sec{{background:#2b3245}}button.on{{background:#f59e0b;color:#111}}#stage{{flex:1;min-height:0;width:100%;display:flex;align-items:center;justify-content:center;overflow:hidden}}#view{{width:100%;height:100%;border:1px solid #2a3040;border-radius:8px;cursor:crosshair;background:#000;touch-action:none;user-select:none;-webkit-user-select:none;outline:none;display:block}}.dot{{position:fixed;width:18px;height:18px;margin:-9px 0 0 -9px;border:2px solid #38bdf8;border-radius:50%;pointer-events:none;animation:p .35s ease-out forwards}}@keyframes p{{to{{transform:scale(2.2);opacity:0}}}}#picker{{position:fixed;inset:0;background:rgba(0,0,0,.6);display:none;align-items:center;justify-content:center;padding:16px;z-index:20}}#sheet{{background:#181c24;border:1px solid #353d52;border-radius:12px;max-width:360px;width:100%;max-height:70vh;overflow:auto;padding:8px;display:flex;flex-direction:column;gap:4px}}#sheet .opt{{text-align:left;background:#232938;color:#eef1f6;font-weight:500;padding:10px 12px}}#sheet .opt.cur{{background:#3b82f6;color:#fff;font-weight:600}}#sheet .opt:disabled{{opacity:.45;cursor:not-allowed}}</style></head><body><div class="bar"><select id="tabs" title="Switch tab"></select><input id="txt" type="text" placeholder="Type text (or click page)" autocomplete="off"><button onclick="sendText()">Send</button><button class="sec" onclick="sendKey('Enter')">↵</button><button class="sec" onclick="sendKey('Backspace')">⌫</button><button class="sec" id="dragBtn" onclick="toggleDrag()" title="Toggle touch drag for slider CAPTCHAs">Drag</button><button class="sec" onclick="toggleFs()" title="Fullscreen">⛶</button><span id="err"></span><button class="done" onclick="finish()">Done — Hand Back</button></div><div id="stage"><img id="view" draggable="false" tabindex="0" alt="Live browser view" /></div><div id="picker"><div id="sheet"></div></div><script>const tok='{token}';let meta={{w:1280,h:800}},alive=true,busy=false,tm=null,prev=null,down=false,drag=false,ts=null,lm=0,wdx=0,wdy=0,wpt=null,wt=null,rt=null,q=Promise.resolve();const post=(p,b)=>fetch('/'+tok+p,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify(b)}});const openPicker=s=>{{sheet.innerHTML='';for(const o of s.options||[]){{const b=document.createElement('button');b.type='button';b.className='opt'+(o.i===s.selected?' cur':'');b.disabled=!!o.d;b.textContent=o.l||'(empty)';b.onclick=()=>{{picker.style.display='none';send({{kind:'select',index:o.i}}).then(()=>kick(60));}};sheet.appendChild(b);}}picker.style.display='flex';}};picker.onclick=e=>{{if(e.target===picker)picker.style.display='none';}};const send=b=>q=q.then(async()=>{{const r=await post('/input',b);if(r.ok){{const d=await r.json().catch(()=>({{}}));if(d.select){{down=false;openPicker(d.select);}}}}}}).catch(()=>{{}});const pt=e=>{{const r=view.getBoundingClientRect();return{{x:Math.max(0,Math.min(meta.w,Math.round(((e.clientX-r.left)/r.width)*meta.w))),y:Math.max(0,Math.min(meta.h,Math.round(((e.clientY-r.top)/r.height)*meta.h)))}};}};const ring=(x,y)=>{{const d=document.createElement('div');d.className='dot';d.style.left=x+'px';d.style.top=y+'px';document.body.appendChild(d);setTimeout(()=>d.remove(),360);}};async function refresh(){{if(!alive||busy)return;busy=true;clearTimeout(tm);try{{const r=await fetch('/'+tok+'/frame');if(r.ok){{const al=r.headers.get('X-Alert');if(al){{err.textContent='Page alert: '+al;err.style.display='inline';}}else{{err.style.display='none';}}meta.w=+r.headers.get('X-Viewport-W')||meta.w;meta.h=+r.headers.get('X-Viewport-H')||meta.h;const u=URL.createObjectURL(await r.blob());view.src=u;if(prev)URL.revokeObjectURL(prev);prev=u;}}else{{err.textContent='Tab unresponsive (HTTP '+r.status+')';err.style.display='inline';}}}}catch{{}}busy=false;if(alive)tm=setTimeout(refresh,350);}}const kick=(ms=100)=>{{clearTimeout(tm);if(alive)tm=setTimeout(refresh,ms);}};function fit(){{const r=stage.getBoundingClientRect();if(r.width<100||r.height<100)return;const sc=Math.min(1,1440/Math.max(r.width,r.height));const w=Math.max(320,Math.round(r.width*sc)),h=Math.max(320,Math.round(r.height*sc));send({{kind:'resize',w,h,mobile:r.width<600}}).then(()=>kick(60));}}window.addEventListener('resize',()=>{{clearTimeout(rt);rt=setTimeout(fit,150);}});window.addEventListener('keydown',e=>{{if(e.key==='Escape'&&picker.style.display==='flex')picker.style.display='none';}});function toggleFs(){{document.fullscreenElement?document.exitFullscreen():document.documentElement.requestFullscreen?.();}}async function loadTabs(){{if(document.activeElement===tabs)return;try{{const r=await fetch('/'+tok+'/tabs');if(!r.ok)return;const d=await r.json();tabs.innerHTML='';for(const t of d.tabs){{const o=document.createElement('option');o.value=t.id;o.textContent=(t.title||t.url||'Tab').slice(0,48);if(t.id===d.active)o.selected=true;tabs.appendChild(o);}}}}catch{{}}}}tabs.onchange=async()=>{{await q;await post('/tab',{{id:tabs.value}});tabs.blur();fit();}};view.addEventListener('pointerdown',e=>{{e.preventDefault();view.focus();try{{view.setPointerCapture(e.pointerId);}}catch{{}}ring(e.clientX,e.clientY);const p=pt(e);if(e.pointerType==='touch'&&!drag){{ts={{cx:e.clientX,cy:e.clientY,lx:e.clientX,ly:e.clientY,moved:false,p}};}}else{{down=true;send({{kind:'down',x:p.x,y:p.y}});}}}});view.addEventListener('pointermove',e=>{{const now=Date.now();if(now-lm<55)return;lm=now;if(ts){{if(Math.hypot(e.clientX-ts.cx,e.clientY-ts.cy)>=10){{ts.moved=true;const dx=ts.lx-e.clientX,dy=ts.ly-e.clientY;ts.lx=e.clientX;ts.ly=e.clientY;send({{kind:'wheel',x:ts.p.x,y:ts.p.y,dx:Math.round(dx*2),dy:Math.round(dy*2)}}).then(()=>kick(80));}}}}else if(down){{const p=pt(e);send({{kind:'move',x:p.x,y:p.y,buttons:1}}).then(()=>kick(80));}}}});const endPtr=e=>{{if(ts){{const c=ts;ts=null;if(!c.moved)send({{kind:'click',x:c.p.x,y:c.p.y}}).then(()=>kick(100));else kick(100);}}else if(down){{down=false;const p=pt(e);send({{kind:'up',x:p.x,y:p.y}}).then(()=>kick(100));}}}};view.addEventListener('pointerup',endPtr);view.addEventListener('pointercancel',endPtr);view.addEventListener('wheel',e=>{{e.preventDefault();wdx+=e.deltaX;wdy+=e.deltaY;wpt=pt(e);if(!wt)wt=setTimeout(()=>{{const d={{kind:'wheel',x:wpt.x,y:wpt.y,dx:Math.round(wdx),dy:Math.round(wdy)}};wdx=wdy=0;wt=null;send(d).then(()=>kick(80));}},50);}},{{passive:false}});view.addEventListener('keydown',e=>{{if(e.metaKey||e.ctrlKey)return;if(e.key.length===1){{e.preventDefault();send({{kind:'text',text:e.key}}).then(()=>kick(90));}}else if(['Enter','Backspace','Tab','Escape','ArrowUp','ArrowDown','ArrowLeft','ArrowRight','PageUp','PageDown','Delete','Home','End'].includes(e.key)){{e.preventDefault();send({{kind:'key',key:e.key}}).then(()=>kick(90));}}}});document.addEventListener('paste',e=>{{if(document.activeElement===txt)return;const t=e.clipboardData?.getData('text');if(t){{e.preventDefault();send({{kind:'text',text:t}}).then(()=>kick(90));}}}});txt.addEventListener('keydown',e=>{{if(e.key==='Enter'){{e.preventDefault();sendText();}}}});function toggleDrag(){{drag=!drag;dragBtn.classList.toggle('on',drag);}}function sendText(){{if(!txt.value)return;const t=txt.value;txt.value='';send({{kind:'text',text:t}}).then(()=>kick(100));}}function sendKey(key){{send({{kind:'key',key}}).then(()=>kick(100));}}async function finish(){{alive=false;clearTimeout(tm);await q;await post('/done',{{}});document.body.innerHTML='<h2 style="margin-top:40px;color:#6ee7b7">Handed back to Yohaku. You can close this tab.</h2>';}}loadTabs();fit();setInterval(()=>alive&&loadTabs(),5000);</script></body></html>"#)
}
