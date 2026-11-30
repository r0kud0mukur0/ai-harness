use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{ErrorKind, MAX_CALL_INPUT_BYTES, MAX_DEFINITION_BYTES, MAX_SOURCE_BYTES};

pub(crate) const VERSION: u32 = 1;
pub(crate) const MAX_FRAME: usize = MAX_CALL_INPUT_BYTES + 1024;
pub(crate) const MAX_INITIAL_FRAME: usize = MAX_SOURCE_BYTES * 6 + MAX_DEFINITION_BYTES + 1024;

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ParentMessage {
    Start {
        version: u32,
        source: String,
        definitions: Vec<Value>,
        timeout_ms: u64,
    },
    Reply {
        id: u32,
        result: Result<Value, String>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum WorkerMessage {
    Call {
        id: u32,
        name: String,
        arguments: Value,
    },
    Finished {
        value: Value,
    },
    Failed {
        kind: ErrorKind,
        message: String,
    },
}

pub(crate) async fn read<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
    limit: usize,
) -> std::io::Result<T> {
    let length = reader.read_u32().await? as usize;
    if length == 0 || length > limit {
        return Err(std::io::Error::other("invalid Code Mode frame length"));
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload).await?;
    serde_json::from_slice(&payload)
        .map_err(|_| std::io::Error::other("invalid Code Mode frame JSON"))
}

pub(crate) async fn write<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    message: &T,
    limit: usize,
) -> std::io::Result<()> {
    let payload = bounded_json(message, limit)
        .map_err(|_| std::io::Error::other("Code Mode frame exceeds limit"))?;
    writer.write_u32(payload.len() as u32).await?;
    writer.write_all(&payload).await?;
    writer.flush().await
}

pub(crate) fn bounded_json<T: Serialize>(
    value: &T,
    limit: usize,
) -> Result<Vec<u8>, serde_json::Error> {
    struct Writer {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl std::io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit - self.bytes.len() {
                return Err(std::io::Error::other("JSON byte limit exceeded"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = Writer {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.bytes)
}
