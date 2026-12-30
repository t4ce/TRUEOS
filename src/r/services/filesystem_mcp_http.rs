//! Loopback MCP endpoint for direct TRUEOSFS operations.

use crate::allports::services::FILESYSTEM_MCP_TCP_PORT;
use crate::r::services::filesystem_mcp_service;
use crate::r::services::mcp_http::{self, ToolCall, ToolReply};

pub const LISTEN_PORT: u16 = FILESYSTEM_MCP_TCP_PORT;

const TOOLS_JSON: &str = r#"[
  {
    "name":"list",
    "description":"List immediate children of a directory in the primary TRUEOSFS root. Results are sorted and bounded.",
    "inputSchema":{
      "type":"object",
      "properties":{
        "path":{"type":"string","description":"TRUEOSFS path, with / as the root"},
        "limit":{"type":"integer","minimum":1,"maximum":512,"default":128}
      },
      "required":["path"],
      "additionalProperties":false
    }
  },
  {
    "name":"stat",
    "description":"Read metadata for a file or directory in the primary TRUEOSFS root.",
    "inputSchema":{
      "type":"object",
      "properties":{"path":{"type":"string"}},
      "required":["path"],
      "additionalProperties":false
    }
  },
  {
    "name":"read_file",
    "description":"Read a bounded byte range from a TRUEOSFS file. Valid UTF-8 is returned as text; binary data is base64.",
    "inputSchema":{
      "type":"object",
      "properties":{
        "path":{"type":"string"},
        "offset":{"type":"integer","minimum":0,"default":0},
        "length":{"type":"integer","minimum":1,"maximum":524288,"default":65536}
      },
      "required":["path"],
      "additionalProperties":false
    }
  },
  {
    "name":"write_file",
    "description":"Create or replace a file through the existing TRUEOSFS content-typed write path. Writes are bounded to 512 KiB per call.",
    "inputSchema":{
      "type":"object",
      "properties":{
        "path":{"type":"string"},
        "content":{"type":"string"},
        "encoding":{"type":"string","enum":["utf8","base64"],"default":"utf8"},
        "create_only":{"type":"boolean","default":false}
      },
      "required":["path","content"],
      "additionalProperties":false
    }
  },
  {
    "name":"mkdir",
    "description":"Create a directory in the primary TRUEOSFS root, optionally creating missing parents.",
    "inputSchema":{
      "type":"object",
      "properties":{
        "path":{"type":"string"},
        "parents":{"type":"boolean","default":false}
      },
      "required":["path"],
      "additionalProperties":false
    }
  },
  {
    "name":"delete",
    "description":"Delete a file or empty directory. Directory trees require recursive=true.",
    "inputSchema":{
      "type":"object",
      "properties":{
        "path":{"type":"string"},
        "recursive":{"type":"boolean","default":false}
      },
      "required":["path"],
      "additionalProperties":false
    }
  },
  {
    "name":"rename",
    "description":"Atomically move or rename a file or directory within the primary TRUEOSFS root.",
    "inputSchema":{
      "type":"object",
      "properties":{
        "source":{"type":"string"},
        "destination":{"type":"string"}
      },
      "required":["source","destination"],
      "additionalProperties":false
    }
  },
  {
    "name":"copy_file",
    "description":"Copy one regular file through TRUEOSFS read/write APIs, preserving its content type and optionally replacing the destination.",
    "inputSchema":{
      "type":"object",
      "properties":{
        "source":{"type":"string"},
        "destination":{"type":"string"},
        "overwrite":{"type":"boolean","default":false}
      },
      "required":["source","destination"],
      "additionalProperties":false
    }
  },
  {
    "name":"roots",
    "description":"List mounted TRUEOSFS roots and identify the primary root used by the operation tools.",
    "inputSchema":{"type":"object","properties":{},"additionalProperties":false}
  },
  {
    "name":"probe",
    "description":"Check primary TRUEOSFS availability, index state, and write limits.",
    "inputSchema":{"type":"object","properties":{},"additionalProperties":false}
  }
]"#;

#[trueos_executor::task]
pub async fn filesystem_mcp_http_task() {
    mcp_http::serve(
        LISTEN_PORT,
        "filesystem-mcp",
        "0.1.0",
        TOOLS_JSON,
        |call: ToolCall| async move {
            match filesystem_mcp_service::execute(&call.name, &call.arguments).await {
                Ok(payload) => ToolReply::ok(payload),
                Err(message) => ToolReply::error(message),
            }
        },
    )
    .await;
}
