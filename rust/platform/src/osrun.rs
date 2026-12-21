use std::collections::VecDeque;
use std::process::Command;
use std::sync::Mutex;

/// Captured result of one external command. Shells are never used: argv is
/// passed directly to the OS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.status == 0
    }
}

/// Narrow seam over OS command execution. All production OS integration goes
/// through this trait so tests can use a deterministic mock and never run real
/// network/system commands.
pub trait CommandRunner: Send + Sync {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: Option<&[(String, String)]>,
    ) -> Result<CommandOutput, String>;
}

#[derive(Debug, Default)]
pub struct SystemRunner;

impl SystemRunner {
    pub fn new() -> Self {
        Self
    }
}

impl CommandRunner for SystemRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: Option<&[(String, String)]>,
    ) -> Result<CommandOutput, String> {
        let mut cmd = Command::new(program);
        cmd.args(args);
        if let Some(env) = env {
            for (k, v) in env {
                cmd.env(k, v);
            }
        }
        let out = cmd
            .output()
            .map_err(|e| format!("platform: run {program}: {e}"))?;
        Ok(CommandOutput {
            status: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

#[derive(Clone, Debug)]
pub struct RecordedCall {
    pub program: String,
    pub args: Vec<String>,
    pub env: Option<Vec<(String, String)>>,
}

/// Deterministic command mock for tests. Responses are consumed in order (or a
/// default error is returned when the queue is empty), and every invocation is
/// recorded so tests can assert exact argv without touching the OS.
#[derive(Debug)]
pub struct MockRunner {
    responses: Mutex<VecDeque<Result<CommandOutput, String>>>,
    pub calls: Mutex<Vec<RecordedCall>>,
    fallback_error: String,
}

impl Default for MockRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl MockRunner {
    pub fn new() -> Self {
        Self {
            responses: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
            fallback_error: "mock runner: unexpected command".to_string(),
        }
    }

    pub fn with_error(message: impl Into<String>) -> Self {
        Self {
            responses: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
            fallback_error: message.into(),
        }
    }

    pub fn push(&self, status: i32, stdout: impl Into<String>, stderr: impl Into<String>) {
        self.responses.lock().unwrap().push_back(Ok(CommandOutput {
            status,
            stdout: stdout.into(),
            stderr: stderr.into(),
        }));
    }

    pub fn push_ok(&self, stdout: impl Into<String>) {
        self.push(0, stdout, "");
    }

    pub fn push_err(&self, message: impl Into<String>) {
        self.responses
            .lock()
            .unwrap()
            .push_back(Err(message.into()));
    }

    pub fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }

    pub fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }
}

impl CommandRunner for MockRunner {
    fn run(
        &self,
        program: &str,
        args: &[String],
        env: Option<&[(String, String)]>,
    ) -> Result<CommandOutput, String> {
        self.calls.lock().unwrap().push(RecordedCall {
            program: program.to_string(),
            args: args.to_vec(),
            env: env.map(|e| e.to_vec()),
        });
        let next = self.responses.lock().unwrap().pop_front();
        match next {
            Some(r) => r,
            None => Err(self.fallback_error.clone()),
        }
    }
}
