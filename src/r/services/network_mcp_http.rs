//! Loopback MCP endpoint for bounded kernel-side HTTP operations.

use crate::allports::services::NETWORK_MCP_TCP_PORT;
use crate::r::services::mcp_http::{self, ToolCall, ToolReply};
use crate::r::services::network_mcp_service;

pub const LISTEN_PORT: u16 = NETWORK_MCP_TCP_PORT;

const TOOLS_JSON: &str = r#"[
  {
    "name":"fetch",
    "description":"Fetch an HTTP or HTTPS URL with bounded redirects, timeout, and decoded response size. UTF-8 bodies are returned as text; binary bodies are base64.",
    "inputSchema":{
      "type":"object",
      "properties":{
        "url":{"type":"string","description":"HTTP or HTTPS URL"},
        "timeout_ms":{"type":"integer","minimum":1,"maximum":90000,"default":15000},
        "max_bytes":{"type":"integer","minimum":1,"maximum":16777216,"default":262144}
      },
      "required":["url"],
      "additionalProperties":false
    }
  },
  {
    "name":"post_json",
    "description":"POST a JSON value over HTTPS through the kernel's reusable TLS client. Returns status, redirect metadata, and a bounded response body.",
    "inputSchema":{
      "type":"object",
      "properties":{
        "url":{"type":"string","description":"HTTPS URL"},
        "body":{"description":"JSON request value"},
        "bearer":{"type":"string","description":"Optional bearer token"},
        "timeout_ms":{"type":"integer","minimum":1,"maximum":90000,"default":15000},
        "max_bytes":{"type":"integer","minimum":1,"maximum":4194304,"default":262144}
      },
      "required":["url","body"],
      "additionalProperties":false
    }
  },
  {
    "name":"download",
    "description":"Fetch a bounded HTTP or HTTPS resource into the primary TRUEOSFS root without launching Trauma or another VM.",
    "inputSchema":{
      "type":"object",
      "properties":{
        "url":{"type":"string","description":"HTTP or HTTPS URL"},
        "path":{"type":"string","description":"Destination path in the primary TRUEOSFS root"},
        "overwrite":{"type":"boolean","default":false},
        "timeout_ms":{"type":"integer","minimum":1,"maximum":90000,"default":15000},
        "max_bytes":{"type":"integer","minimum":1,"maximum":67108864,"default":16777216}
      },
      "required":["url","path"],
      "additionalProperties":false
    }
  },
  {
    "name":"probe",
    "description":"Check network MCP readiness and report the capabilities exposed by the existing kernel transport.",
    "inputSchema":{"type":"object","properties":{},"additionalProperties":false}
  }
]"#;

#[trueos_executor::task]
pub async fn network_mcp_http_task() {
    mcp_http::serve(
        LISTEN_PORT,
        "network-mcp",
        "0.1.0",
        TOOLS_JSON,
        |call: ToolCall| async move {
            match network_mcp_service::execute(&call.name, &call.arguments).await {
                Ok(payload) => ToolReply::ok(payload),
                Err(message) => ToolReply::error(message),
            }
        },
    )
    .await;
}
