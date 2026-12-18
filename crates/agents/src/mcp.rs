//! MCP client (guide §13.2): bridge a Model Context Protocol server's tools
//! into the skill registry.
//!
//! One config file per server under `sica-settings/mcp/`, stdio transport,
//! **tools only** — resources and prompts are a different shape of thing and
//! the registry has nowhere to put them.
//!
//! ```toml
//! # sica-settings/mcp/filesystem.toml
//! command = "npx"
//! args    = ["-y", "@modelcontextprotocol/server-filesystem", "."]
//! enabled = true
//! [env]
//! NODE_ENV = "production"
//! ```
//!
//! Each remote tool becomes a [`McpTool`] named `mcp__<server>__<tool>`,
//! normalised to the function-name charset so a server that ships a tool
//! called `read file!` still produces a name a provider will accept. Its
//! `positional_args` come from the schema's `required` list, everything
//! else in `properties` becomes an optional arg, and the schema itself goes
//! into the `tools` array *verbatim* — an MCP tool's arguments are typed
//! (numbers, booleans, nested objects) and flattening them to strings the
//! way the built-in skills do would lose exactly what makes them callable.
//!
//! **Failures are never fatal.** A server that will not start, a config
//! that will not parse, a `tools/list` that times out: each is a warning the
//! operator reads, and the agent comes up with the tools it does have. An
//! MCP server is somebody else's process; the harness must not be hostage
//! to it.
//!
//! **On-demand servers** (dsh port plan 7.3). A hosted server can bring
//! dozens of tools whose schemas alone are larger than a local model's
//! window. With `tool_loading = "on-demand"` its tools are listed by name
//! and one short line, and `mcp__<server>__load_tools` returns the full
//! description and arguments of the ones the model names. They stay
//! callable under their own names the whole time, so hooks and approval
//! rules see the same calls either way, and the prompt never changes.
//!
//! Results are untrusted (`trusted() == false`): an MCP server returns text
//! from wherever it fetched it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::skill::{Skill, SkillContext, SkillOutcome};

/// How long a server gets to start up and answer `tools/list`. A server
/// that npx has to download can be slow the first time; beyond this it is
/// holding up backend start, which is worse than doing without its tools.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// Wall clock for one `tools/call`.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// One `sica-settings/mcp/<name>.toml`.
#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    /// Executable to run. Launched directly, not through a shell — an MCP
    /// server is a program plus argv, and a shell in between only adds a
    /// quoting layer to get wrong.
    pub command: String,
    #[serde(default)]
    pub args:    Vec<String>,
    #[serde(default)]
    pub env:     BTreeMap<String, String>,
    /// Working directory for the child. Relative paths resolve against the
    /// agent's working directory; absent means the working directory.
    #[serde(default)]
    pub cwd:     Option<String>,
    /// Set `false` to keep the file but not start the server.
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub tool_loading: ToolLoading,
}

/// How a server's tools reach the prompt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolLoading {
    /// Every description and schema, on every request.
    #[default]
    Full,
    /// A name and one line each; the rest on request.
    OnDemand,
}

/// Characters of description an on-demand tool is listed with.
const SHORT_DESCRIPTION: usize = 160;

fn default_true() -> bool {
    true
}

/// Directory holding the per-server config files.
pub fn config_dir() -> PathBuf {
    sica_core::paths::workspace_root().join("sica-settings").join("mcp")
}

/// Read every `*.toml` in `dir`. The file stem is the server name. Returns
/// the configs in name order plus warnings for the files that would not
/// parse — a malformed config must not hide the servers that are fine.
pub fn read_configs(dir: &Path) -> (Vec<(String, ServerConfig)>, Vec<String>) {
    let mut out = Vec::new();
    let mut warnings = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        // No directory is the normal case: MCP is opt-in.
        Err(_) => return (out, warnings),
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("toml")))
        .collect();
    paths.sort();
    for path in paths {
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
        if name.is_empty() {
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                warnings.push(format!("mcp: {} unreadable: {e}", path.display()));
                continue;
            }
        };
        match toml::from_str::<ServerConfig>(&text) {
            Ok(cfg) => out.push((name, cfg)),
            Err(e) => warnings.push(format!("mcp: {} is malformed: {e}", path.display())),
        }
    }
    (out, warnings)
}

/// A connected server. Held behind an `Arc` by every tool it provides, so
/// the child process outlives the `load` call and one connection serves all
/// of that server's tools.
pub struct McpConnection {
    pub server: String,
    service: Service,
}

impl McpConnection {
    async fn call(&self, tool: &str, arguments: Map<String, Value>) -> Result<String, String> {
        let params =
            rmcp::model::CallToolRequestParams::new(tool.to_string()).with_arguments(arguments);
        let fut = self.service.call_tool(params);
        let result = match tokio::time::timeout(CALL_TIMEOUT, fut).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                return Err(format!("{}/{tool} failed: {e}. {}", self.server, what_is_known(&e)))
            }
            Err(_) => {
                return Err(format!(
                    "{}/{tool} timed out after {}s. {OUTCOME_UNKNOWN}",
                    self.server,
                    CALL_TIMEOUT.as_secs()
                ));
            }
        };
        let text = render_content(&result);
        if result.is_error.unwrap_or(false) {
            // The server said the *tool* failed, which is a normal outcome
            // the model reads and corrects — not a transport error.
            return Err(text);
        }
        Ok(text)
    }
}

const OUTCOME_UNKNOWN: &str = "Whether it took effect is not known: check before you call it again.";

/// Whether a call that failed on the way can be repeated safely.
fn what_is_known(e: &rmcp::ServiceError) -> &'static str {
    use rmcp::ServiceError as E;
    match e {
        E::McpError(_) => "The server refused the call; nothing ran.",
        E::TransportSend(_) => "The call never reached the server.",
        _ => OUTCOME_UNKNOWN,
    }
}

/// Flatten an MCP result into the text the model reads. Non-text blocks are
/// named rather than dropped: "there was an image here" is information, and
/// silently returning nothing for an image-only result would read as an
/// empty success.
pub fn render_content(result: &rmcp::model::CallToolResult) -> String {
    use rmcp::model::ContentBlock;
    let mut parts: Vec<String> = Vec::new();
    for block in &result.content {
        match block {
            ContentBlock::Text(t) => parts.push(t.text.clone()),
            ContentBlock::Image(_) => parts.push("[image content omitted]".into()),
            ContentBlock::Audio(_) => parts.push("[audio content omitted]".into()),
            ContentBlock::Resource(_) => parts.push("[embedded resource omitted]".into()),
            ContentBlock::ResourceLink(r) => parts.push(format!("[resource link: {}]", r.uri)),
            // `ContentBlock` is `#[non_exhaustive]`: a newer block kind must
            // read as "something was here", never as nothing at all.
            _ => parts.push("[unsupported content block omitted]".into()),
        }
    }
    if parts.is_empty() {
        if let Some(v) = &result.structured_content {
            // A server that answers only with `structuredContent` is
            // conformant; returning nothing for it would be our bug.
            return serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string());
        }
        return "[the tool returned no content]".to_string();
    }
    parts.join("\n")
}

/// One remote tool, as a local skill.
pub struct McpTool {
    conn:        Arc<McpConnection>,
    /// The name the server knows it by.
    remote:      String,
    /// `mcp__<server>__<tool>`, normalised.
    name:        String,
    description: String,
    /// The server's own JSON Schema, passed to the provider verbatim.
    schema:      Value,
    required:    Vec<String>,
    optional:    Vec<String>,
    /// Listed by name and one line: the loader to name after a failure.
    loader:      Option<String>,
    short:       String,
}

impl McpTool {
    pub fn remote_name(&self) -> &str {
        &self.remote
    }

    fn list_on_demand(&mut self, loader: &str) {
        let line = self.description.lines().next().unwrap_or("").trim();
        self.short = line.chars().take(SHORT_DESCRIPTION).collect();
        if line.chars().count() > SHORT_DESCRIPTION {
            self.short.push('…');
        }
        self.loader = Some(loader.to_string());
    }
}

/// `mcp__<server>__load_tools`: the full description and arguments of an
/// on-demand server's tools.
pub struct McpLoader {
    name:        String,
    description: String,
    tools:       Vec<Arc<McpTool>>,
}

impl McpLoader {
    fn new(server: &str, tools: Vec<Arc<McpTool>>) -> Self {
        Self {
            name: tool_name(server, "load_tools"),
            description: format!(
                "[{server}] Read what this server's tools do and which arguments they take. They \
                 are listed by name only, so load the ones you need, separated by commas, before \
                 you first call them."
            ),
            tools,
        }
    }

    fn explain(&self, wanted: &str) -> Result<String, String> {
        let mut out = Vec::new();
        for name in wanted.split([',', ' ', '\n']).map(|n| n.trim_matches(['\'', '"', '`', '[', ']'])) {
            if name.is_empty() {
                continue;
            }
            let tool = self
                .tools
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(name) || t.remote.eq_ignore_ascii_case(name))
                .ok_or_else(|| {
                    let all: Vec<&str> = self.tools.iter().map(|t| t.name.as_str()).collect();
                    format!("no tool `{name}` on this server. It has: {}", all.join(", "))
                })?;
            out.push(format!(
                "## {}\n{}\n\nArguments (JSON Schema):\n{}",
                tool.name, tool.description, tool.schema
            ));
        }
        if out.is_empty() {
            return Err("missing `tools` arg — name the tools to load".into());
        }
        Ok(out.join("\n\n"))
    }
}

#[async_trait]
impl Skill for McpLoader {
    fn name(&self) -> &str { &self.name }
    fn description(&self) -> &str { &self.description }
    fn positional_args(&self) -> Vec<String> { vec!["tools".into()] }
    fn verbatim(&self) -> bool { true }

    async fn run(&self, args: Value, _ctx: SkillContext) -> SkillOutcome {
        let wanted = match args.get("tools") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(a)) => {
                a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")
            }
            _ => String::new(),
        };
        match self.explain(&wanted) {
            Ok(summary) => SkillOutcome { ok: true, summary },
            Err(summary) => SkillOutcome { ok: false, summary },
        }
    }
}

/// `mcp__<server>__<tool>`, with every character outside the function-name
/// charset replaced. Providers reject names with spaces or punctuation, and
/// a tool that cannot be named cannot be called.
pub fn tool_name(server: &str, tool: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
            .collect()
    };
    format!("mcp__{}__{}", clean(server), clean(tool))
}

/// Split a schema's `properties` into the required names (in the schema's
/// own `required` order) and the rest (sorted, so the catalogue is stable
/// across runs).
pub fn split_args(schema: &Value) -> (Vec<String>, Vec<String>) {
    let required: Vec<String> = schema
        .get("required")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let mut optional: Vec<String> = schema
        .get("properties")
        .and_then(|v| v.as_object())
        .map(|o| {
            o.keys()
                .filter(|k| !required.contains(k))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    optional.sort();
    (required, optional)
}

#[async_trait]
impl Skill for McpTool {
    fn name(&self) -> &str { &self.name }
    fn description(&self) -> &str {
        if self.loader.is_some() { &self.short } else { &self.description }
    }
    fn positional_args(&self) -> Vec<String> { self.required.clone() }
    fn optional_args(&self) -> Vec<String> { self.optional.clone() }
    fn timeout(&self) -> Duration { CALL_TIMEOUT + Duration::from_secs(10) }

    /// The server's own schema, verbatim. An MCP tool's arguments are typed;
    /// the registry's default all-strings shape would make a tool taking a
    /// number or an array uncallable.
    fn parameters_schema(&self) -> Option<Value> {
        // An on-demand tool takes any object: its schema comes from the
        // loader, and the server still checks what it is sent.
        Some(match self.loader {
            Some(_) => serde_json::json!({ "type": "object", "properties": {} }),
            None => self.schema.clone(),
        })
    }

    async fn run(&self, args: Value, _ctx: SkillContext) -> SkillOutcome {
        let arguments = match args {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            other => {
                return SkillOutcome {
                    ok: false,
                    summary: format!("expected an arguments object, got {other}"),
                };
            }
        };
        match self.conn.call(&self.remote, arguments).await {
            Ok(text) => SkillOutcome { ok: true, summary: text },
            Err(mut summary) => {
                if let Some(loader) = &self.loader {
                    summary += &format!("\n(`{loader} '{}'` shows its arguments.)", self.remote);
                }
                SkillOutcome { ok: false, summary }
            }
        }
    }
}

/// Start a server, list its tools by name and stop it again: what
/// Settings › Integrations' "Test" does.
pub async fn probe(name: &str, cfg: &ServerConfig) -> Result<Vec<String>, String> {
    let (service, tools) = open(name, cfg).await?;
    let names = tools.into_iter().map(|t| t.name.to_string()).collect();
    let _ = service.cancel().await;
    Ok(names)
}

type Service = rmcp::service::RunningService<rmcp::RoleClient, ()>;

/// Connect to one server and turn its tools into skills.
///
/// Every failure path returns `Err(String)`: the caller reports it and
/// carries on. Nothing here is allowed to be fatal.
pub async fn connect(name: &str, cfg: &ServerConfig) -> Result<Vec<Arc<dyn Skill>>, String> {
    let (service, tools) = open(name, cfg).await?;
    let conn = Arc::new(McpConnection { server: name.to_string(), service });
    let on_demand = cfg.tool_loading == ToolLoading::OnDemand;
    let loader = tool_name(name, "load_tools");
    let tools: Vec<Arc<McpTool>> = tools
        .into_iter()
        .map(|t| {
            let schema = Value::Object((*t.input_schema).clone());
            let (required, optional) = split_args(&schema);
            let description = match t.description.as_deref() {
                Some(d) if !d.trim().is_empty() => format!("[{name}] {}", d.trim()),
                // A tool with no description is still callable; naming its
                // server is more use to the model than an empty string.
                _ => format!("[{name}] {} (no description provided)", t.name),
            };
            let mut tool = McpTool {
                conn: conn.clone(),
                remote: t.name.to_string(),
                name: tool_name(name, &t.name),
                description,
                schema,
                required,
                optional,
                loader: None,
                short: String::new(),
            };
            if on_demand {
                tool.list_on_demand(&loader);
            }
            Arc::new(tool)
        })
        .collect();
    let mut out: Vec<Arc<dyn Skill>> = tools.iter().map(|t| t.clone() as Arc<dyn Skill>).collect();
    if on_demand {
        out.push(Arc::new(McpLoader::new(name, tools)));
    }
    Ok(out)
}

async fn open(name: &str, cfg: &ServerConfig) -> Result<(Service, Vec<rmcp::model::Tool>), String> {
    use rmcp::ServiceExt;
    use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};

    // MCP servers are process-wide (one connection per config file, made at
    // startup), so they get the process default rather than a session's own
    // directory — there is no session in scope when they are spawned.
    let root = sica_core::paths::working_dir();
    let cwd = match &cfg.cwd {
        Some(c) if Path::new(c).is_absolute() => PathBuf::from(c),
        Some(c) => root.join(c),
        None => root,
    };
    let command = tokio::process::Command::new(&cfg.command).configure(|c| {
        c.args(&cfg.args).current_dir(&cwd);
        for (k, v) in &cfg.env {
            c.env(k, v);
        }
    });
    let transport = TokioChildProcess::new(command)
        .map_err(|e| format!("mcp: {name} would not start ({}): {e}", cfg.command))?;

    let service = tokio::time::timeout(CONNECT_TIMEOUT, ().serve(transport))
        .await
        .map_err(|_| {
            format!(
                "mcp: {name} did not finish initialising within {}s",
                CONNECT_TIMEOUT.as_secs()
            )
        })?
        .map_err(|e| format!("mcp: {name} initialise failed: {e}"))?;

    let tools = tokio::time::timeout(CONNECT_TIMEOUT, service.list_all_tools())
        .await
        .map_err(|_| format!("mcp: {name} did not answer tools/list in time"))?
        .map_err(|e| format!("mcp: {name} tools/list failed: {e}"))?;

    Ok((service, tools))
}

/// What a load produced: the skills to register, and everything the
/// operator needs told.
pub struct LoadReport {
    pub tools:    Vec<Arc<dyn Skill>>,
    pub warnings: Vec<String>,
    /// `(server, tool count)` for the servers that came up.
    pub servers:  Vec<(String, usize)>,
}

/// Read `dir`, start every enabled server, and collect their tools.
pub async fn load_all(dir: &Path) -> LoadReport {
    let (configs, mut warnings) = read_configs(dir);
    let mut tools = Vec::new();
    let mut servers = Vec::new();
    for (name, cfg) in configs {
        if !cfg.enabled {
            continue;
        }
        match connect(&name, &cfg).await {
            Ok(t) => {
                let loader = tool_name(&name, "load_tools");
                let own = t.iter().filter(|s| s.name() != loader).count();
                servers.push((name, own));
                tools.extend(t);
            }
            Err(e) => warnings.push(e),
        }
    }
    LoadReport { tools, warnings, servers }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Quiet;
    impl crate::agent::EventSink for Quiet {
        fn emit(&self, _ev: protocol::Event) {}
    }

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sica-mcp-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_missing_config_dir_is_not_an_error() {
        // MCP is opt-in; almost every installation has no such directory.
        let (cfgs, warns) = read_configs(Path::new("no/such/dir"));
        assert!(cfgs.is_empty());
        assert!(warns.is_empty());
    }

    #[test]
    fn configs_load_in_name_order_and_default_to_enabled() {
        let dir = tempdir("cfg");
        std::fs::write(
            dir.join("zeta.toml"),
            "command = \"node\"\nargs = [\"z.js\"]\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("alpha.toml"),
            "command = \"npx\"\nargs = [\"-y\", \"srv\"]\nenabled = false\n\
             [env]\nTOKEN = \"x\"\n",
        )
        .unwrap();
        // Not a config; must be ignored rather than warned about.
        std::fs::write(dir.join("README.md"), "notes").unwrap();

        let (cfgs, warns) = read_configs(&dir);
        assert!(warns.is_empty(), "{warns:?}");
        assert_eq!(cfgs.len(), 2);
        assert_eq!(cfgs[0].0, "alpha");
        assert!(!cfgs[0].1.enabled);
        assert_eq!(cfgs[0].1.env.get("TOKEN").map(String::as_str), Some("x"));
        assert_eq!(cfgs[1].0, "zeta");
        assert!(cfgs[1].1.enabled, "enabled defaults to true");
        assert_eq!(cfgs[1].1.args, vec!["z.js".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_malformed_config_warns_and_the_others_still_load() {
        let dir = tempdir("bad");
        std::fs::write(dir.join("broken.toml"), "command =\n").unwrap();
        std::fs::write(dir.join("good.toml"), "command = \"node\"\n").unwrap();
        let (cfgs, warns) = read_configs(&dir);
        assert_eq!(cfgs.len(), 1, "the good one must still load");
        assert_eq!(cfgs[0].0, "good");
        assert_eq!(warns.len(), 1);
        assert!(warns[0].contains("malformed"), "{warns:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_are_normalised_to_the_function_charset() {
        // Providers reject a function name with a space or a bang in it, and
        // a tool that cannot be named cannot be called.
        assert_eq!(tool_name("fs", "read_file"), "mcp__fs__read_file");
        assert_eq!(tool_name("my server", "read file!"), "mcp__my_server__read_file_");
        assert_eq!(tool_name("a.b", "c/d"), "mcp__a_b__c_d");
    }

    #[test]
    fn required_and_optional_come_from_the_schema() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "path":      { "type": "string" },
                "recursive": { "type": "boolean" },
                "depth":     { "type": "number" },
            },
            "required": ["path"],
        });
        let (req, opt) = split_args(&schema);
        assert_eq!(req, vec!["path".to_string()]);
        // Sorted, so the catalogue does not reshuffle between runs.
        assert_eq!(opt, vec!["depth".to_string(), "recursive".to_string()]);
    }

    /// A real server process speaking MCP over stdio, in one line of
    /// PowerShell per message, so the on-demand path is tested through the
    /// client and not around it.
    #[cfg(windows)]
    #[tokio::test]
    async fn an_on_demand_server_is_listed_short_and_explained_on_request() {
        let dir = tempdir("ondemand");
        let script = dir.join("server.ps1");
        let long = "x".repeat(400);
        std::fs::write(&script, format!(r#"
while ($null -ne ($line = [Console]::In.ReadLine())) {{
  $m = $line | ConvertFrom-Json
  if ($null -eq $m.id) {{ continue }}
  $r = switch ($m.method) {{
    'initialize' {{ '{{"protocolVersion":"2024-11-05","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"t","version":"1"}}}}' }}
    'tools/list' {{ '{{"tools":[{{"name":"find","description":"Find things. {long}\nMore.","inputSchema":{{"type":"object","properties":{{"depth":{{"type":"integer"}}}},"required":["depth"]}}}}]}}' }}
    default {{ '{{"content":[{{"type":"text","text":"found it"}}]}}' }}
  }}
  [Console]::Out.WriteLine('{{"jsonrpc":"2.0","id":' + ($m.id | ConvertTo-Json) + ',"result":' + $r + '}}')
}}
"#)).unwrap();
        let cfg = |loading: &str| -> ServerConfig {
            toml::from_str(&format!(
                "command = \"powershell\"\nargs = [\"-NoProfile\", \"-ExecutionPolicy\", \"Bypass\", \
                 \"-File\", {:?}]\ntool_loading = \"{loading}\"\n",
                script.display().to_string()
            ))
            .unwrap()
        };
        assert_eq!(probe("srv", &cfg("full")).await.unwrap(), ["find"]);

        let skills = connect("srv", &cfg("on-demand")).await.unwrap();
        let mut registry = crate::registry::SkillRegistry::new();
        skills.iter().for_each(|s| registry.register(s.clone()));
        let listed = registry.catalogue_markdown();
        assert!(listed.contains("mcp__srv__find") && !listed.contains(&long), "{listed}");
        assert!(!registry.tools_json().to_string().contains("integer"));

        let run = |name: &str, args: Value| {
            let skill = registry.get(name).unwrap();
            let ctx = SkillContext { sub: crate::ToolSubAgent::root(Arc::new(Quiet)) };
            async move { skill.run(args, ctx).await }
        };
        let loaded = run("mcp__srv__load_tools", serde_json::json!({ "tools": "find" })).await;
        assert!(loaded.ok && loaded.summary.contains(&long) && loaded.summary.contains("integer"));
        let missing = run("mcp__srv__load_tools", serde_json::json!({ "tools": "fnd" })).await;
        assert!(!missing.ok && missing.summary.contains("mcp__srv__find"), "{}", missing.summary);
        let called = run("mcp__srv__find", serde_json::json!({ "depth": 2 })).await;
        assert_eq!((called.ok, called.summary.as_str()), (true, "found it"));
        drop((registry, skills));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_call_says_whether_it_may_have_run() {
        let refused = rmcp::ErrorData::invalid_params("bad", None);
        assert!(what_is_known(&rmcp::ServiceError::McpError(refused)).contains("nothing ran"));
        assert!(what_is_known(&rmcp::ServiceError::TransportClosed).contains("not known"));
    }

    #[test]
    fn a_schema_without_properties_yields_no_args() {
        let (req, opt) = split_args(&serde_json::json!({ "type": "object" }));
        assert!(req.is_empty());
        assert!(opt.is_empty());
    }

    #[test]
    fn text_blocks_join_and_non_text_blocks_are_named() {
        use rmcp::model::{CallToolResult, ContentBlock};
        let result = CallToolResult::success(vec![
            ContentBlock::text("first"),
            ContentBlock::image("base64", "image/png"),
            ContentBlock::text("second"),
        ]);
        assert_eq!(render_content(&result), "first\n[image content omitted]\nsecond");
    }

    #[test]
    fn a_structured_only_result_is_rendered_rather_than_lost() {
        use rmcp::model::CallToolResult;
        let mut result = CallToolResult::success(Vec::new());
        result.structured_content = Some(serde_json::json!({ "count": 3 }));
        assert!(render_content(&result).contains("\"count\": 3"));
    }

    #[test]
    fn an_empty_result_says_so_rather_than_returning_nothing() {
        use rmcp::model::CallToolResult;
        let result = CallToolResult::success(Vec::new());
        assert_eq!(render_content(&result), "[the tool returned no content]");
    }

    #[tokio::test]
    async fn a_server_that_will_not_start_is_a_warning_not_a_failure() {
        // The rule that matters: an MCP server is somebody else's process,
        // and the harness must come up without it.
        let dir = tempdir("nostart");
        std::fs::write(
            dir.join("ghost.toml"),
            "command = \"this-binary-does-not-exist-anywhere\"\n",
        )
        .unwrap();
        let report = load_all(&dir).await;
        assert!(report.tools.is_empty());
        assert!(report.servers.is_empty());
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains("would not start"), "{:?}", report.warnings);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_disabled_server_is_skipped_without_a_warning() {
        let dir = tempdir("disabled");
        std::fs::write(
            dir.join("off.toml"),
            "command = \"this-binary-does-not-exist-anywhere\"\nenabled = false\n",
        )
        .unwrap();
        let report = load_all(&dir).await;
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert!(report.tools.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
