//! Test-only executable, enabled exclusively by the test-worker Cargo feature.
use harness_code_mode::{ErrorKind, MAX_CALL_INPUT_BYTES, MAX_DEFINITION_BYTES, MAX_SOURCE_BYTES};
use serde_json::json;
use tokio::io::AsyncWriteExt;

#[path = "../../src/protocol.rs"]
mod protocol;
use protocol::{MAX_FRAME, MAX_INITIAL_FRAME, ParentMessage, WorkerMessage};

async fn emit(output: &mut tokio::io::Stdout, message: WorkerMessage) {
    protocol::write(output, &message, MAX_FRAME).await.unwrap();
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut input = tokio::io::stdin();
    let mut output = tokio::io::stdout();
    let initial: ParentMessage = protocol::read(&mut input, MAX_INITIAL_FRAME).await.unwrap();
    let ParentMessage::Start {
        source,
        version: protocol::VERSION,
        ..
    } = initial
    else {
        std::process::exit(2)
    };
    match source.as_str() {
        "environment" => {
            emit(
                &mut output,
                WorkerMessage::Finished {
                    value: json!({
                        "path": std::env::var_os("PATH").is_some(),
                        "marker": std::env::var_os("HARNESS_CODE_MODE_TEST_SENTINEL").is_some(),
                    }),
                },
            )
            .await
        }
        "abrupt" => std::process::exit(7),
        "oversized_frame" => {
            output.write_u32(u32::MAX).await.unwrap();
            output.flush().await.unwrap();
        }
        "truncated" | "partial_stall" => {
            output.write_u32(100).await.unwrap();
            output.write_all(b"{}").await.unwrap();
            output.flush().await.unwrap();
            if source == "truncated" {
                std::process::exit(0)
            }
        }
        "malformed" | "identity" => {
            let text: &[u8] = if source == "malformed" {
                b"not json"
            } else {
                br#"{"type":"call","id":0,"name":"allowed","arguments":{},"owner_id":"forged"}"#
            };
            output.write_u32(text.len() as u32).await.unwrap();
            output.write_all(text).await.unwrap();
            output.flush().await.unwrap();
        }
        "out_of_order" => {
            emit(
                &mut output,
                WorkerMessage::Call {
                    id: 1,
                    name: "allowed".into(),
                    arguments: json!({}),
                },
            )
            .await
        }
        "repeated_id" => {
            for _ in 0..2 {
                emit(
                    &mut output,
                    WorkerMessage::Call {
                        id: 0,
                        name: "allowed".into(),
                        arguments: json!({}),
                    },
                )
                .await;
            }
        }
        "excess_calls" => {
            for id in 0..33 {
                emit(
                    &mut output,
                    WorkerMessage::Call {
                        id,
                        name: "allowed".into(),
                        arguments: json!({}),
                    },
                )
                .await;
            }
        }
        "parallel" | "stop_reading_replies" => {
            for id in 0..32 {
                emit(
                    &mut output,
                    WorkerMessage::Call {
                        id,
                        name: "allowed".into(),
                        arguments: json!({}),
                    },
                )
                .await;
            }
            if source == "parallel" {
                for _ in 0..32 {
                    let _: ParentMessage = protocol::read(&mut input, MAX_FRAME).await.unwrap();
                }
                emit(&mut output, WorkerMessage::Finished { value: json!(32) }).await;
            }
        }
        "oversized_arguments" => {
            emit(
                &mut output,
                WorkerMessage::Call {
                    id: 0,
                    name: "allowed".into(),
                    arguments: json!({"x": "x".repeat(65536)}),
                },
            )
            .await
        }
        "oversized_result" => {
            emit(
                &mut output,
                WorkerMessage::Finished {
                    value: json!("x".repeat(32768)),
                },
            )
            .await
        }
        "late_call" => {
            emit(
                &mut output,
                WorkerMessage::Finished {
                    value: json!({"done":true}),
                },
            )
            .await;
            emit(
                &mut output,
                WorkerMessage::Call {
                    id: 0,
                    name: "allowed".into(),
                    arguments: json!({}),
                },
            )
            .await;
        }
        "unknown" | "recursive" => {
            let name = if source == "unknown" {
                "unknown"
            } else {
                "code_mode"
            };
            emit(
                &mut output,
                WorkerMessage::Call {
                    id: 0,
                    name: name.into(),
                    arguments: json!({}),
                },
            )
            .await;
            let reply: ParentMessage = protocol::read(&mut input, MAX_FRAME).await.unwrap();
            let denied = matches!(
                reply,
                ParentMessage::Reply {
                    id: 0,
                    result: Err(_)
                }
            );
            emit(
                &mut output,
                WorkerMessage::Finished {
                    value: json!({"denied":denied}),
                },
            )
            .await;
        }
        "input_budget" => {
            for id in 0..32 {
                emit(
                    &mut output,
                    WorkerMessage::Call {
                        id,
                        name: "allowed".into(),
                        arguments: json!({"x":"x".repeat(65000)}),
                    },
                )
                .await;
            }
            let mut denied = 0;
            for _ in 0..32 {
                let reply: ParentMessage = protocol::read(&mut input, MAX_FRAME).await.unwrap();
                if matches!(reply, ParentMessage::Reply { result: Err(_), .. }) {
                    denied += 1;
                }
            }
            emit(
                &mut output,
                WorkerMessage::Finished {
                    value: json!({"denied":denied}),
                },
            )
            .await;
        }
        "stall" => {}
        _ => std::process::exit(3),
    }
    // Stay alive so each test exercises explicit parent kill and reap, even on success.
    std::future::pending::<()>().await;
}
