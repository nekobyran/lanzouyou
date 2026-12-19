use std::io::{self, BufRead, Write};

use serde_json::{json, Value};

type Dispatcher = fn(&str) -> String;

fn main() {
    let stdin = io::stdin();
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let Some(response) = handle_rpc(&line) else {
            continue;
        };
        if writeln!(stdout, "{response}")
            .and_then(|_| stdout.flush())
            .is_err()
        {
            break;
        }
    }
}

fn handle_rpc(request: &str) -> Option<String> {
    let parsed: Value = match serde_json::from_str(request) {
        Ok(value) => value,
        Err(_) => return Some(rpc_error(Value::Null, -32700, "Parse error")),
    };
    if parsed.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(rpc_error(Value::Null, -32600, "Invalid Request"));
    }
    let id = parsed.get("id").cloned();
    let Some(method) = parsed.get("method").and_then(Value::as_str) else {
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request",
        ));
    };
    if id.is_none() {
        return match method {
            "notifications/initialized" => None,
            _ => None,
        };
    }
    let id = id.expect("request id checked above");
    let result = match method {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "lanzouyou", "version": lanzouyou_core::version()}
        }),
        "tools/list" => json!({"tools": [
            tool_definition(
                "lanzouyou_parser_dispatch",
                "Execute one standalone LanzouYOU user/parser-core command. Management/login/upload commands are rejected.",
            ),
            tool_definition(
                "lanzouyou_management_dispatch",
                "Execute one standalone LanzouYOU authenticated cloud-management command. Public parser/catalog commands are rejected.",
            ),
            tool_definition(
                "lanzouyou_dispatch",
                "Legacy compatibility entrypoint exposing the combined LanzouYOU Rust command surface.",
            ),
        ]}),
        "tools/call" => {
            let Some(params) = parsed.get("params") else {
                return Some(rpc_error(id, -32602, "Missing params"));
            };
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(rpc_error(id, -32602, "Missing tool name"));
            };
            let Some(dispatcher) = dispatcher_for_tool(name) else {
                return Some(rpc_error(id, -32602, "Unknown tool"));
            };
            let Some(command) = params.get("arguments").and_then(|v| v.get("command")) else {
                return Some(rpc_error(id, -32602, "Missing command"));
            };
            let core = dispatcher(&command.to_string());
            let core_json: Value = match serde_json::from_str(&core) {
                Ok(value) => value,
                Err(_) => return Some(rpc_error(id, -32603, "Invalid core response")),
            };
            let Some(ok) = core_json.get("ok").and_then(Value::as_bool) else {
                return Some(rpc_error(id, -32603, "Invalid core envelope"));
            };
            json!({
                "content": [{"type": "text", "text": core}],
                "structuredContent": core_json,
                "isError": !ok
            })
        }
        _ => return Some(rpc_error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string())
}

fn tool_definition(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": {"command": {"type": "object"}},
            "required": ["command"],
            "additionalProperties": false
        }
    })
}

fn dispatcher_for_tool(name: &str) -> Option<Dispatcher> {
    match name {
        "lanzouyou_parser_dispatch" => Some(lanzouyou_core::parser_dispatch_json),
        "lanzouyou_management_dispatch" => Some(lanzouyou_core::management_dispatch_json),
        "lanzouyou_dispatch" => Some(lanzouyou_core::dispatch_json),
        _ => None,
    }
}

fn rpc_error(id: Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(request: &str) -> Value {
        serde_json::from_str(&handle_rpc(request).expect("request must receive response")).unwrap()
    }

    #[test]
    fn initialize_and_tools_list_expose_independent_cores() {
        let init = value(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#);
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["result"]["serverInfo"]["name"], "lanzouyou");

        let tools = value(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
        let tools = tools["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 3);
        assert_eq!(tools[0]["name"], "lanzouyou_parser_dispatch");
        assert_eq!(tools[1]["name"], "lanzouyou_management_dispatch");
        assert_eq!(tools[2]["name"], "lanzouyou_dispatch");
    }

    #[test]
    fn tools_call_routes_to_requested_core_scope() {
        let parser = value(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"lanzouyou_parser_dispatch","arguments":{"command":{"op":"runtime_capabilities"}}}}"#,
        );
        assert_eq!(parser["result"]["structuredContent"]["ok"], true);
        assert_eq!(parser["result"]["isError"], false);

        let rejected = value(
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"lanzouyou_parser_dispatch","arguments":{"command":{"op":"login","account":"a","password":"b"}}}}"#,
        );
        assert_eq!(rejected["result"]["structuredContent"]["ok"], false);
        assert_eq!(
            rejected["result"]["structuredContent"]["error"]["code"],
            "unsupported_core_command"
        );
    }

    #[test]
    fn notifications_have_no_response() {
        assert!(handle_rpc(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
    }

    #[test]
    fn invalid_requests_are_explicit_errors() {
        assert_eq!(value("{")["error"]["code"], -32700);
        assert_eq!(
            value(r#"{"id":1,"method":"tools/list"}"#)["error"]["code"],
            -32600
        );
        assert_eq!(
            value(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"wrong"}}"#)
                ["error"]["code"],
            -32602
        );
    }
}
