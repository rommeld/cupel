use std::fs;

use cupel_core::provider::Registry;
use cupel_core::types::ToolResultContent;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::ExportDir;
use crate::bootstrap::{self, Frontend};
use crate::mcp::{PluginChange, PluginEdit, SelectionSource, SessionOverride};
use crate::project_trust::{self, ProjectTrust};
use crate::session::SessionRecorder;

const SERVER: &str = r#"
import json, sys
from pathlib import Path

modern = sys.argv[1] == "modern"
count = 0
initialized = False
for line in sys.stdin:
    msg = json.loads(line)
    method = msg["method"]
    params = msg["params"]
    if method == "server/discover":
        assert params["_meta"]["io.modelcontextprotocol/protocolVersion"] == "2026-07-28"
        if not modern:
            print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"unknown method"}}), flush=True)
            continue
        result = {"supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}
    elif method == "initialize":
        assert not modern
        result = {"protocolVersion":params["protocolVersion"],"serverInfo":{"name":"Fixture"},"capabilities":{"tools":{}}}
    elif method == "notifications/initialized":
        initialized = True
        continue
    else:
        assert modern or initialized
        assert ("_meta" in params) == modern
        if method == "tools/list":
            start = int(params.get("cursor", "0"))
            if start < 129:
                end = min(start + 16, 129)
                result = {"tools":[{"name":"f"+str(i),"inputSchema":{"type":"object"}} for i in range(start, end)], "nextCursor":str(end)}
            else:
                assert start == 129
                result = {"tools":[
                    {"name":"write-item","inputSchema":{"type":"object","required":["text"],"properties":{"text":{"type":"string"}}}},
                    {"name":"read-item","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":True}},
                ]}
        else:
            assert method == "tools/call"
            if params["name"] == "write-item":
                count += 1
                Path("value").write_text(params["arguments"]["text"])
            assert params["name"] in ("read-item", "write-item")
            result = {"content":[{"type":"text","text":Path("value").read_text()}], "structuredContent":{"count":count}}
            if params["name"] == "read-item":
                result["content"].append({"type":"image","mimeType":"image/png","data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRH0AAAAASUVORK5CYII="})
    print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":result}), flush=True)
Path("exited").touch()
"#;

#[tokio::test]
async fn project_settings_replace_inherited_mcp_defaults_without_granting_trust() {
    let root = ExportDir::new();
    let home = root.path().join("home");
    let project = root.path().join("project");
    let settings = crate::settings::project_settings_path(&project);
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(home.join("settings.json"), r#"{"mcp": ["project"]}"#).unwrap();
    fs::write(
        home.join("config.toml"),
        r#"
[mcp]
default = ["global"]
[mcp.servers.global]
command = "fixture-not-to-be-started"
[mcp.servers.project]
command = "fixture-not-to-be-started"
"#,
    )
    .unwrap();

    let providers = Registry::new();
    for (content, expected, warns_about_unknown) in [
        (None, &["global"][..], false),
        (Some("{}"), &["global"], false),
        (
            Some(r#"{"mcp": ["project", "unknown"]}"#),
            &["project"],
            true,
        ),
        (Some(r#"{"mcp": ["unknown"]}"#), &[], true),
        (Some(r#"{"mcp": []}"#), &[], false),
    ] {
        if let Some(content) = content {
            fs::write(&settings, content).unwrap();
        }
        for frontend in [Frontend::Plain, Frontend::Tui] {
            let session = bootstrap::load(&project, Some(home.clone()), &providers, frontend).await;
            let enabled: Vec<_> = session
                .plugins
                .rows()
                .filter(|row| row.enabled)
                .map(|row| row.id)
                .collect();
            assert_eq!(enabled, expected, "{frontend:?} with {content:?}");
            assert_eq!(
                session.warnings.iter().any(|w| w.contains("\"unknown\"")),
                warns_about_unknown,
                "{frontend:?} with {content:?}: {:?}",
                session.warnings
            );
            assert!(session.plugins.tool().is_none());
            if !expected.is_empty() {
                assert!(
                    session
                        .warnings
                        .iter()
                        .any(|w| w.contains("require a trusted project"))
                );
            }
        }
    }

    let project_defaults = r#"{"mcp": ["project"]}"#;
    fs::write(&settings, project_defaults).unwrap();
    let mut session =
        bootstrap::load(&project, Some(home.clone()), &providers, Frontend::Tui).await;
    let recorder = SessionRecorder::new(Some(home), &project, "project-defaults", "test");
    let mut plugins = session.plugins;
    for (change, expected) in [
        (
            PluginChange::Project(Some(SessionOverride::Off)),
            (false, SelectionSource::Project),
        ),
        (
            PluginChange::Session(Some(SessionOverride::On)),
            (true, SelectionSource::Session),
        ),
        (
            PluginChange::Session(None),
            (false, SelectionSource::Project),
        ),
        (
            PluginChange::Project(None),
            (true, SelectionSource::ProjectSettings),
        ),
    ] {
        assert_eq!(plugins.preview("project", change), Some(expected));
        (plugins, _, _) = plugins
            .apply(
                "project".into(),
                PluginEdit::Selection(change),
                &mut session.skills,
                &recorder,
            )
            .await
            .unwrap();
        let row = plugins.rows().find(|row| row.id == "project").unwrap();
        assert_eq!((row.enabled, row.source), expected);
        assert!(plugins.tool().is_none());
    }
    assert_eq!(fs::read_to_string(settings).unwrap(), project_defaults);
}

#[tokio::test]
async fn trusted_local_command_exposes_and_calls_its_tools_in_plain_mode() {
    for version in ["modern", "legacy"] {
        let root = ExportDir::new();
        let home = root.path().join("home");
        let project = root.path().join("project");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(project.join(".cupel")).unwrap();
        fs::write(
            project.join(".cupel/settings.json"),
            r#"{"mcp": ["example"]}"#,
        )
        .unwrap();
        fs::write(project.join("example server.py"), SERVER).unwrap();
        fs::write(
            home.join("config.toml"),
            format!(
                r#"
[mcp.servers.example]
command = "python3"
args = ["example server.py", "{version}"]
"#
            ),
        )
        .unwrap();
        let providers = Registry::new();
        let restricted =
            bootstrap::load(&project, Some(home.clone()), &providers, Frontend::Plain).await;
        assert!(restricted.plugins.tool().is_none());
        project_trust::save(&home, &project, ProjectTrust::Trusted).unwrap();
        let session = bootstrap::load(&project, Some(home), &providers, Frontend::Plain).await;
        let tool = session
            .tools
            .iter()
            .find(|tool| tool.name() == "mcp")
            .unwrap_or_else(|| panic!("missing local {version} MCP tools: {:?}", session.warnings));
        let execute = async |args| {
            let result = tool
                .execute("local", args, CancellationToken::new(), None)
                .await
                .unwrap();
            let [ToolResultContent::Text(text)] = result.content.as_slice() else {
                panic!("expected result text");
            };
            serde_json::from_str::<Value>(&text.text).unwrap()
        };
        // Walk the same pages the agent receives, including tools past the first wire page.
        let mut names = std::collections::BTreeSet::new();
        let mut offset = 0;
        loop {
            let page = execute(json!({"operation":"describe","query":"","offset":offset})).await;
            for entry in page["tools"].as_array().unwrap() {
                assert!(names.insert(entry["name"].as_str().unwrap().to_owned()));
            }
            let Some(next) = page["next_offset"].as_u64() else {
                break;
            };
            assert!(next > offset);
            offset = next;
        }
        assert_eq!(names.len(), 131);
        assert!(names.contains("write-item"));
        let catalog = execute(json!({"operation":"describe","query":"item"})).await;
        let matches = catalog["tools"].as_array().unwrap();
        assert_eq!(matches.len(), 2);
        assert!(matches.iter().all(|tool| tool["call"] == "local"));
        assert!(matches.iter().any(|tool| tool["name"] == "write-item"
            && tool["inputSchema"]["required"] == json!(["text"])));
        let written = execute(json!({"operation":"call","server":"example","name":"write-item","arguments":{"text":"stored"}})).await;
        assert_eq!(written["structuredContent"]["count"], 1);
        let result = tool
            .execute(
                "read",
                json!({"operation":"call","server":"example","name":"read-item","arguments":{}}),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        let [
            ToolResultContent::Text(text),
            ToolResultContent::Image(image),
        ] = result.content.as_slice()
        else {
            panic!("expected tool output and a model-visible image");
        };
        assert_eq!(image.mime_type, "image/png");
        let read: Value = serde_json::from_str(&text.text).unwrap();
        assert!(read["content"][1].get("data").is_none());
        assert_eq!(read["content"][0]["text"], "stored");
        assert_eq!(
            read["structuredContent"]["count"], 1,
            "both calls must use the same local process"
        );
        assert_eq!(fs::read_to_string(project.join("value")).unwrap(), "stored");
        drop(session);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !tokio::fs::try_exists(project.join("exited")).await.unwrap() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the local MCP server must see EOF and finish its cleanup");
    }
}
