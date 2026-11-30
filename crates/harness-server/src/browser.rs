use harness_provisioner::{SandboxHandle, proto::ExecRequest};
use serde_json::Value;

/// The browser process is isolated in the same account VM as its project.
/// Preview/tool callers share one browser context and profile per project.
pub async fn execute(h: &SandboxHandle, root: &str, env: &[(String,String)], input: &Value) -> anyhow::Result<Value> {
    let files=h.scoped_files(root)?;
    files.write(".harness/browser-driver.cjs",include_bytes!("browser-driver.cjs"),true).await?;
    let payload=serde_json::to_vec(input)?;
    anyhow::ensure!(payload.len()<=32768,"browser request is too large");
    let mut req=ExecRequest::new(["node",".harness/browser-driver.cjs"]).cwd(root).stdin(payload).timeout_ms(60000);
    req.env.extend(env.iter().cloned());req.max_output_bytes=Some(2*1024*1024);
    let output=h.exec_collect(req).await?;
    let result:Value=serde_json::from_str(&output.stdout_lossy()).map_err(|_|anyhow::anyhow!("Browser runtime unavailable. Install Node.js, Playwright and Chromium in the project VM."))?;
    if let Some(error)=result.get("error").and_then(Value::as_str){anyhow::bail!("{error}");}
    Ok(result)
}
