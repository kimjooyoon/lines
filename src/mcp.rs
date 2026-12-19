//! Serves a language's questions as tools, by the Model Context Protocol: JSON-RPC, one message on a line.

use std::io::{BufRead, Write};
use std::process::ExitCode;

use serde_json::{Value, json};

use crate::{Document, Store, Tool};

impl<D: Document> Tool<D> {
    pub(crate) fn serve(&self, store: &mut Store<D>) -> ExitCode {
        let mut out = std::io::stdout();
        for line in std::io::stdin().lock().split(b'\n') {
            let Ok(line) = line else { return ExitCode::FAILURE };
            if let Some(reply) = self.reply(store, &String::from_utf8_lossy(&line))
                && writeln!(out, "{reply}").and_then(|()| out.flush()).is_err()
            {
                return ExitCode::FAILURE;
            }
        }
        ExitCode::SUCCESS
    }

    /// The reply to one message. A notification, which has no id, gets none.
    pub(crate) fn reply(&self, store: &mut Store<D>, message: &str) -> Option<Value> {
        let error = |id: &Value, code: i32, text: &str| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}});
        let Ok(message) = serde_json::from_str::<Value>(message) else {
            return Some(error(&Value::Null, -32700, "not JSON"));
        };
        let id = message.get("id")?;
        let result = match message["method"].as_str().unwrap_or("") {
            "initialize" => json!({
                "protocolVersion": message["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": self.name, "version": env!("CARGO_PKG_VERSION")},
            }),
            "ping" => json!({}),
            "tools/list" => json!({"tools": self.tools()}),
            "tools/call" => {
                let (name, arguments) =
                    (message["params"]["name"].as_str().unwrap_or(""), &message["params"]["arguments"]);
                let argument = arguments.as_object().and_then(|all| all.values().next()?.as_str()).unwrap_or("");
                let result = self.ask(store, name, argument);
                let failed = result.is_err();
                json!({"content": [{"type": "text", "text": result.unwrap_or_else(|e| e)}], "isError": failed})
            }
            _ => return Some(error(id, -32601, "no such method")),
        };
        Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    pub(crate) fn tools(&self) -> Vec<Value> {
        let tool = |name: &str, help: &str, argument: Option<&str>| {
            let properties = argument.map(|a| json!({a: {"type": "string"}})).unwrap_or(json!({}));
            let required: Vec<_> = argument.into_iter().collect();
            json!({"name": name, "description": help, "inputSchema": {"type": "object", "properties": properties, "required": required}})
        };
        let mut tools: Vec<_> = self.questions.iter().map(|q| tool(q.name, q.help, q.argument)).collect();
        let batch = "many calls in one: `TOOL ARGUMENT` on each line, answers in the same order, one on a line";
        tools.push(tool("batch", batch, Some("calls")));
        tools.push(tool(
            "add",
            &format!("add statements, one on a line, all or none: {}", (self.statement)()),
            Some("statements"),
        ));
        let forget = "lose a private text of yours for good, which was added as \"~TEXT\"";
        tools.push(tool("forget", forget, Some("text")));
        tools
    }
}
