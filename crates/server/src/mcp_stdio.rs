//! 本地 stdio MCP 传输模式：从 stdin 逐行读取 JSON-RPC 2.0 请求，
//! 并发派发到 `mcp_http::dispatch_jsonrpc` 并串行写回 stdout，
//! 确保长耗时工具执行期间 `notifications/cancelled` 仍能被及时读取并取消在途请求。

use crate::mcp_http::{
    dispatch_jsonrpc, JsonRpcError, JsonRpcRequest, JsonRpcResponse, SharedRuntime,
};
use anyhow::Result;
use serde_json::Value;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

pub async fn run_stdio(runtime: SharedRuntime) -> Result<()> {
    let stdin = tokio::io::stdin();
    let stdout = Arc::new(Mutex::new(tokio::io::stdout()));
    let mut lines = BufReader::new(stdin).lines();
    let mut tasks = tokio::task::JoinSet::new();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let rt = runtime.clone();
        let out = Arc::clone(&stdout);
        tasks.spawn(async move {
            let response = match serde_json::from_str::<JsonRpcRequest>(&trimmed) {
                Ok(req) => dispatch_jsonrpc(&rt, req, "stdio", "stdio").await,
                Err(err) => Some(JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("JSON-RPC 解析失败: {err}"),
                    }),
                }),
            };
            if let Some(resp) = response {
                if let Ok(encoded) = serde_json::to_string(&resp) {
                    let mut guard = out.lock().await;
                    let _ = guard.write_all(encoded.as_bytes()).await;
                    let _ = guard.write_all(b"\n").await;
                    let _ = guard.flush().await;
                }
            }
        });
    }

    // stdin 关闭后等待在途任务收尾并清理托管后台进程与外部 MCP 子进程
    while tasks.join_next().await.is_some() {}
    let _ = runtime.exec_plugin.stop_all_background().await;
    runtime.external_mcp.shutdown_all().await;
    Ok(())
}
