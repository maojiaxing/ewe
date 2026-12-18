//! 本机 Web DevTools。配对只接受启动宿主的交互终端输入，不从 Web 或 HostRegistry 接受批准。
mod drafts;
mod files;
pub mod ipc;
pub(crate) mod preview;

use crate::context::PlatformContext;
use anyhow::{Result, ensure};
use ewe_shell::devtools::{Observations, block_path};
use ipc::Connection;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, IsTerminal};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::time::timeout;
use ulid::Ulid;

const TTL: Duration = Duration::from_secs(1800);
const PAIR_TIMEOUT: Duration = Duration::from_secs(60);
const METHODS: &[&str] = &[
    "dev.inspect",
    "dev.capabilities",
    "dev.layout.tree",
    "dev.mod.list",
    "dev.mod.inspect",
    "dev.diagnostics.list",
    "dev.events.subscribe",
];

struct Grant {
    token: String,
    block: String,
    preview: bool,
    workspace: Option<Arc<Mutex<drafts::Workspace>>>,
    expires: Instant,
}

#[derive(Default)]
struct Control {
    pending: Option<(String, oneshot::Sender<bool>)>,
    last_request: Option<Instant>,
    revocations: u64,
    grants: HashMap<String, Grant>,
}

impl Control {
    fn grant(&self, view: &str, token: Option<&str>, now: Instant) -> Result<&Grant, &'static str> {
        self.grants
            .get(view)
            .filter(|g| Some(g.token.as_str()) == token && now < g.expires)
            .ok_or("denied")
    }
}

struct Service {
    id: String,
    ctx: PlatformContext,
    public: Option<std::path::PathBuf>,
    obs: Arc<Mutex<Observations>>,
    previews: Arc<preview::PreviewHub>,
    control: Mutex<Control>,
}

pub(crate) struct Server {
    _endpoint: ipc::Endpoint,
    previews: Arc<preview::PreviewHub>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.previews.close_all();
        self.task.abort();
    }
}

pub(crate) fn start(
    ctx: PlatformContext,
    obs: Arc<Mutex<Observations>>,
    previews: Arc<preview::PreviewHub>,
    public: Option<std::path::PathBuf>,
) -> Result<Server> {
    let id = obs.lock().unwrap().instance_id().to_owned();
    let (listener, endpoint) = ipc::listen(&ipc::runtime_dir(true)?, &id)?;
    let service = Arc::new(Service {
        id,
        ctx,
        public,
        obs,
        previews: previews.clone(),
        control: Mutex::default(),
    });
    if io::stdin().is_terminal() && io::stderr().is_terminal() {
        let weak = Arc::downgrade(&service);
        std::thread::Builder::new()
            .name("devtools-confirm".into())
            .spawn(move || {
                for line in io::stdin().lines().map_while(Result::ok) {
                    let Some(service) = weak.upgrade() else { break };
                    let mut control = service.control.lock().unwrap();
                    match line.split_whitespace().collect::<Vec<_>>().as_slice() {
                        ["revoke"] => {
                            control.revocations += 1;
                            control.grants.clear();
                            control.pending = None;
                            service.previews.close_all();
                            eprintln!("[devtools] 已撤销所有配对");
                        }
                        [action @ ("allow" | "deny"), code]
                            if control.pending.as_ref().is_some_and(|(c, _)| c == code) =>
                        {
                            let (_, tx) = control.pending.take().unwrap();
                            let _ = tx.send(*action == "allow");
                        }
                        _ => {}
                    }
                }
            })?;
    }
    let task = tokio::spawn(async move {
        let mut clients = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream,_)) = accepted else { break };
                    if clients.len() < 32 && ipc::check_peer(&stream).is_ok() {
                        let service = service.clone();
                        clients.spawn(async move {
                            let _ = service.handle(Connection::new(stream)).await;
                        });
                    }
                }
                _ = clients.join_next(), if !clients.is_empty() => {}
            }
        }
    });
    Ok(Server {
        _endpoint: endpoint,
        previews,
        task,
    })
}

type RpcResult = Result<Value, &'static str>;

impl Service {
    async fn handle(self: Arc<Self>, mut stream: Connection) -> Result<()> {
        let mut greeted = false;
        let mut auth = None;
        loop {
            let req = timeout(Duration::from_secs(5), ipc::read(&mut stream)).await??;
            let id = &req["id"];
            let p = &req["params"];
            let method = req["method"].as_str().unwrap_or_default();
            ensure!(req["jsonrpc"] == "2.0" && (id.is_string() || id.is_number()) && p.is_object());
            let view = p["viewId"].as_str().unwrap_or_default();
            let result = if method == "dev.hello" {
                greeted = p["protocol"] == 1 && p["instanceId"] == self.id;
                if greeted {
                    let views = self.obs.lock().unwrap().views();
                    let scopes = if self.ctx.dev_defaults {
                        vec!["inspect"]
                    } else {
                        vec!["inspect", "draft", "preview"]
                    };
                    Ok(
                        json!({"protocol":1,"instanceId":self.id,"platform":"web","views":views,"scopes":scopes,
                        "mode":if self.ctx.dev_defaults {"defaults"} else {"user"}}),
                    )
                } else {
                    Err("unsupported")
                }
            } else if !greeted {
                Err("denied")
            } else if !self.obs.lock().unwrap().connected(view) {
                Err("target_unavailable")
            } else if method == "dev.pair" {
                self.pair(&mut stream, view, p).await
            } else if drafts::METHODS.contains(&method) {
                let service = self.clone();
                let request = req.clone();
                let token = auth.clone();
                tokio::task::spawn_blocking(move || {
                    let p = &request["params"];
                    service.draft(
                        p["viewId"].as_str().unwrap_or_default(),
                        token.as_deref(),
                        request["method"].as_str().unwrap_or_default(),
                        p,
                    )
                })
                .await
                .unwrap_or(Err("recovery_required"))
            } else if preview::METHODS.contains(&method) {
                let service = self.clone();
                let request = req.clone();
                let token = auth.clone();
                tokio::task::spawn_blocking(move || {
                    let p = &request["params"];
                    service.preview(
                        p["viewId"].as_str().unwrap_or_default(),
                        token.as_deref(),
                        request["method"].as_str().unwrap_or_default(),
                        p,
                    )
                })
                .await
                .unwrap_or(Err("recovery_required"))
            } else {
                if method == "dev.auth" {
                    auth = p["token"].as_str().map(str::to_owned);
                }
                self.authorized(method, view, auth.as_deref(), p)
            };
            let reply = match result {
                Ok(data) => json!({"jsonrpc":"2.0","id":id,"result":data}),
                Err(kind) => {
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32001,"message":kind,"data":{"kind":kind}}})
                }
            };
            timeout(Duration::from_secs(5), ipc::write(&mut stream, &reply)).await??;
        }
    }

    async fn pair(&self, stream: &mut Connection, view: &str, p: &Value) -> RpcResult {
        let block = p["blockId"].as_str().ok_or("denied")?;
        let scope = p["scope"].as_str().ok_or("invalid_params")?;
        let draft = !self.ctx.dev_defaults
            && matches!(scope, "inspect,draft" | "inspect,draft,preview")
            && block == "right-sidebar";
        let preview = draft && scope == "inspect,draft,preview";
        if (!draft && scope != "inspect")
            || !io::stdin().is_terminal()
            || !io::stderr().is_terminal()
            || block.len() > 128
            || !block
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        {
            return Err("denied");
        }
        if block_path(&self.ctx.shell.lock().unwrap().active_layout().root, block).is_none() {
            return Err("target_unavailable");
        }
        let code = Ulid::new().to_string()[18..].to_string();
        let (tx, rx) = oneshot::channel();
        let generation = {
            let mut ctl = self.control.lock().unwrap();
            if ctl.pending.as_ref().is_some_and(|(_, tx)| !tx.is_closed())
                || ctl
                    .last_request
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
            {
                return Err("busy");
            }
            ctl.last_request = Some(Instant::now());
            ctl.pending = Some((code.clone(), tx));
            ctl.revocations
        };
        ipc::write(
            stream,
            &json!({"jsonrpc":"2.0","method":"dev.pair.pending","params":{"code":code}}),
        )
        .await
        .map_err(|_| "denied")?;
        eprintln!(
            "[devtools] {} / Web {view} / {block}：允许本机 CLI {access}（含路径，30 分钟）？核对校验码后输入 allow {code} 或 deny {code}；输入 revoke 撤销全部。",
            self.id,
            access = if preview {
                "只读检查、隔离草稿及隔离预览（不接触生产业务，不发布）"
            } else if draft {
                "只读检查及创建、构建、删除隔离草稿（不发布）"
            } else {
                "只读检查"
            }
        );
        if !timeout(PAIR_TIMEOUT, rx)
            .await
            .map_err(|_| "timeout")?
            .unwrap_or(false)
        {
            return Err("denied");
        }
        let views = self.obs.lock().unwrap().views();
        if !views.iter().any(|id| id == view) {
            return Err("target_unavailable");
        }
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|_| "denied")?;
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let mut ctl = self.control.lock().unwrap();
        if ctl.revocations != generation {
            return Err("denied");
        }
        ctl.grants
            .retain(|v, g| views.contains(v) && g.expires > Instant::now());
        self.previews.close_for_view(view);
        ctl.grants.insert(
            view.into(),
            Grant {
                token: token.clone(),
                block: block.into(),
                preview,
                workspace: draft.then(Default::default),
                expires: Instant::now() + TTL,
            },
        );
        Ok(
            json!({"token":token,"viewId":view,"blockId":block,"scope":scope,"expiresIn":TTL.as_secs()}),
        )
    }

    fn authorized(&self, method: &str, view: &str, token: Option<&str>, p: &Value) -> RpcResult {
        let (block, draft, preview) = {
            let mut ctl = self.control.lock().unwrap();
            let g = ctl.grant(view, token, Instant::now())?;
            if method == "dev.unpair" {
                ctl.revocations += 1;
                ctl.grants.remove(view);
                self.previews.close_for_view(view);
                return Ok(json!({"revoked":true}));
            }
            if method == "dev.auth" {
                let scope = if g.preview {
                    "inspect,draft,preview"
                } else if g.workspace.is_some() {
                    "inspect,draft"
                } else {
                    "inspect"
                };
                return Ok(json!({"scope":scope}));
            }
            (g.block.clone(), g.workspace.is_some(), g.preview)
        };
        if !METHODS.contains(&method) {
            return Err("unsupported");
        }
        if p.get("blockId").is_some_and(|b| b != &block) {
            return Err("denied");
        }
        let (name, key, authored, effective, layout_error) = {
            let shell = self.ctx.shell.lock().unwrap();
            let (key, authored) =
                block_path(&shell.active_layout().root, &block).ok_or("target_unavailable")?;
            let (_, effective) =
                block_path(&shell.effective_layout().root, &block).ok_or("target_unavailable")?;
            (
                shell.active_layout_name.clone(),
                key,
                authored,
                effective,
                shell.last_error.is_some(),
            )
        };
        if p.get("modKey").is_some_and(|m| m != &key) {
            return Err("denied");
        }
        let mut item = {
            let obs = self.obs.lock().unwrap();
            if !obs.connected(view) {
                return Err("target_unavailable");
            }
            if matches!(method, "dev.diagnostics.list" | "dev.events.subscribe") {
                let since = p
                    .get("since")
                    .map_or(Some(0), Value::as_u64)
                    .ok_or("invalid_params")?;
                return Ok(if method == "dev.events.subscribe" {
                    obs.events(view, &block, &key, since)
                } else {
                    obs.diagnostics(view, &block, &key, since)
                });
            }
            obs.inspect(view, &block, &key)
        };
        let ctx = &self.ctx;
        let absolute = |path: &std::path::Path| std::path::absolute(path).ok();
        let sdk = absolute(&ctx.config_dir.join("ewe.d.ts"));
        let (source, dir) = match key.strip_prefix("frame/") {
            Some(screen) => ("frame", ctx.user_frame_dir.join(screen)),
            None => ("user", ctx.user_mods_dir.join(&key)),
        };
        item["source"] = json!(if ctx.dev_defaults { "defaults" } else { source });
        item["path"] = json!(absolute(&dir));
        let layout = json!({"name":name,"authored":authored,"effective":effective,"rendered":item["instance"],"hasError":layout_error});
        Ok(match method {
            "dev.capabilities" => {
                if ctx.dev_defaults {
                    return Ok(
                        json!({"platform":"web","mode":"defaults","methods":METHODS,"granted":["inspect"],
                        "blockId":block,"sdk":sdk,"registeredHostMethods":ctx.registry.method_names(),"modules":ctx.registry.module_names(),
                        "unsupported":["draft","preview","capture","verify","activation"]}),
                    );
                }
                let granted = if preview {
                    vec!["inspect", "draft", "preview"]
                } else if draft {
                    vec!["inspect", "draft"]
                } else {
                    vec!["inspect"]
                };
                json!({"platform":"web","methods":([METHODS,drafts::METHODS,preview::METHODS].concat()),"granted":granted,"blockId":block,
                "scenario":ewe_shell::draft::SCENARIO,"draftBlock":"right-sidebar","skill":"ewe-mod-development",
                "fixtures":["two-sessions","three-sessions","empty-sessions","theme-light","theme-dark"],
                "sdk":sdk,"registeredHostMethods":ctx.registry.method_names(),"modules":ctx.registry.module_names(),
                "unsupported":["capture","verify","activation"]})
            }
            "dev.layout.tree" => layout,
            "dev.mod.list" => json!({"items":[item]}),
            "dev.mod.inspect" => item,
            _ => {
                json!({"instanceId":self.id,"viewId":view,"platform":"web","version":env!("CARGO_PKG_VERSION"),
                "paths":{"config":absolute(&ctx.config_dir),"data":absolute(&ctx.data_dir),"state":absolute(&ctx.state_dir),
                    "cache":absolute(&ctx.cache_dir),"mods":absolute(&ctx.user_mods_dir),"frame":absolute(&ctx.user_frame_dir),"sdk":sdk},
                "layout":layout,"blockId":block,"mod":item})
            }
        })
    }
}

#[test]
fn grants_expire_and_cannot_follow_a_different_view() {
    let now = Instant::now();
    let mut control = Control::default();
    control.grants.insert(
        "v".into(),
        Grant {
            token: "secret".into(),
            block: "slot".into(),
            preview: false,
            workspace: None,
            expires: now + TTL,
        },
    );
    assert!(control.grant("v", Some("secret"), now).is_ok());
    assert!(control.grant("v", Some("secret"), now + TTL).is_err());
    assert!(control.grant("other", Some("secret"), now).is_err());
    assert!(control.grant("v", Some("wrong"), now).is_err());
    control.grants.clear();
    assert!(control.grant("v", Some("secret"), now).is_err());
}
