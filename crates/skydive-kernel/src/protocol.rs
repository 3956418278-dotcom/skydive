use serde::{Deserialize, Serialize};
use skydive_core::{
    ActionBatch, ActionBatchOutcome, AuditEntry, DoTaskOutcome, DoTaskRequest, DoctorCheck,
    GuideRequest, HealthReport, ObservationPayload, PolicyVerdict, Rect, SessionMode, SkydiveError,
    TargetSelector, WindowInfo, WindowStateOp,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WindowCommand {
    List {
        #[serde(default)]
        target: TargetSelector,
    },
    Focus {
        #[serde(default)]
        target: TargetSelector,
        window_id: Option<u64>,
        title_contains: Option<String>,
        #[serde(default)]
        approval_token: Option<String>,
    },
    MoveResize {
        #[serde(default)]
        target: TargetSelector,
        window_id: u64,
        rect: Rect,
        #[serde(default)]
        approval_token: Option<String>,
    },
    SetState {
        #[serde(default)]
        target: TargetSelector,
        window_id: u64,
        state: WindowStateOp,
        #[serde(default)]
        approval_token: Option<String>,
    },
    Close {
        #[serde(default)]
        target: TargetSelector,
        window_id: u64,
        #[serde(default)]
        approval_token: Option<String>,
    },
    Launch {
        #[serde(default)]
        target: TargetSelector,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        isolated: bool,
        #[serde(default)]
        approval_token: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WaitRequest {
    Settled {
        #[serde(default)]
        target: TargetSelector,
        #[serde(default = "default_quiet")]
        quiet_ms: u64,
        #[serde(default = "default_timeout")]
        timeout_ms: u64,
        #[serde(default)]
        window_id: Option<u64>,
        #[serde(default)]
        region: Option<Rect>,
    },
    Element {
        #[serde(default)]
        target: TargetSelector,
        #[serde(default)]
        role: Option<skydive_core::UiRole>,
        name_contains: String,
        #[serde(default = "default_elem_timeout")]
        timeout_ms: u64,
    },
}

fn default_quiet() -> u64 {
    180
}
fn default_timeout() -> u64 {
    2500
}
fn default_elem_timeout() -> u64 {
    5000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ClipboardRequest {
    Read {
        #[serde(default)]
        target: TargetSelector,
    },
    Write {
        #[serde(default)]
        target: TargetSelector,
        text: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SessionCommand {
    Status,
    EmergencyStop,
    Resume,
    ShutdownSandbox,
    CleanupOrphans,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PolicyCommand {
    GetConfig,
    AuditTail {
        #[serde(default = "default_audit_limit")]
        limit: usize,
    },
    DryRun {
        batch: ActionBatch,
    },
}

fn default_audit_limit() -> usize {
    25
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    Doctor,
    Observe(skydive_core::ObserveRequest),
    Act(ActionBatch),
    DoTask(DoTaskRequest),
    Windows(WindowCommand),
    Guide(GuideRequest),
    Wait(WaitRequest),
    Clipboard(ClipboardRequest),
    Session(SessionCommand),
    Policy(PolicyCommand),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum DaemonPayload {
    Pong {
        version: String,
    },
    Doctor {
        checks: Vec<DoctorCheck>,
    },
    Observation(ObservationPayload),
    ActionOutcome(ActionBatchOutcome),
    DoTaskOutcome(DoTaskOutcome),
    Windows {
        mode: SessionMode,
        windows: Vec<WindowInfo>,
        launched_pid: Option<u32>,
    },
    Ack {
        mode: SessionMode,
        message: String,
    },
    WaitResult {
        mode: SessionMode,
        satisfied: bool,
        elapsed_ms: u64,
    },
    Clipboard {
        mode: SessionMode,
        text: Option<String>,
    },
    Health(HealthReport),
    PolicyInfo {
        safety: skydive_core::SafetyConfig,
        audit: Vec<AuditEntry>,
        verdict: Option<PolicyVerdict>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DaemonResponse {
    Ok { payload: DaemonPayload },
    Err { error: SkydiveError },
}

pub const MAX_RPC_FRAME_BYTES: usize = 32 * 1024 * 1024;

pub async fn write_rpc_frame<W, T>(writer: &mut W, msg: &T) -> std::io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
    T: Serialize,
{
    use tokio::io::AsyncWriteExt;
    let payload = serde_json::to_vec(msg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if payload.len() > MAX_RPC_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "RPC frame exceeds maximum allowed size",
        ));
    }
    let len = (payload.len() as u32).to_be_bytes();
    writer.write_all(&len).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_rpc_frame<R, T>(reader: &mut R) -> std::io::Result<Option<T>>
where
    R: tokio::io::AsyncRead + Unpin,
    T: serde::de::DeserializeOwned,
{
    use tokio::io::AsyncReadExt;
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_RPC_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid RPC frame length {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let val = serde_json::from_slice(&buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(val))
}

