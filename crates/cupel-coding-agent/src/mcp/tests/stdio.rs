use std::fs;

use cupel_core::provider::Registry;
use cupel_core::types::ToolResultContent;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::ExportDir;
use crate::bootstrap::{self, Frontend};
use crate::project_trust::{self, ProjectTrust};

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
async fn trusted_local_command_exposes_and_calls_its_tools_in_plain_mode() {
    for version in ["modern", "legacy"] {
        let root = ExportDir::new();
        let home = root.path().join("home");
        let project = root.path().join("project");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("example server.py"), SERVER).unwrap();
        fs::write(
            home.join("config.toml"),
            format!(
                r#"
[mcp]
default = ["example"]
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
