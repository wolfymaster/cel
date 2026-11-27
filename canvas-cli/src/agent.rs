//! Running an agent: a prompt in, an answer out. The agent is any command that reads the prompt
//! on stdin and prints its answer on stdout, configured per user; no credentials pass through
//! this crate.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use canvas_extract::{ProcessConfig, run_process};
use serde::Deserialize;

use crate::error::Error;

/// Default deadline for one agent run; an LLM agent over a whole unit is slow.
pub const DEFAULT_AGENT_TIMEOUT_SECS: u64 = 600;
/// Longest deadline a config may ask for.
pub const MAX_AGENT_TIMEOUT_SECS: u64 = 4 * 60 * 60;
/// Default cap on what the agent may print (stdout plus stderr).
pub const DEFAULT_AGENT_MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
/// Largest output cap a config may ask for.
pub const MAX_AGENT_MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
/// How much of the agent's stderr an error carries.
const STDERR_TAIL_BYTES: usize = 2048;

const CONFIG_DIR: &str = "canvas";
const CONFIG_FILE: &str = "config.toml";
const XDG_CONFIG_HOME: &str = "XDG_CONFIG_HOME";
const HOME: &str = "HOME";

/// Asks an agent one question. Synchronous, one prompt at a time.
pub trait AgentRunner {
    /// Returns the agent's complete answer. Fails when the agent cannot run or does not finish
    /// successfully; judging the answer is the caller's business.
    fn run(&self, prompt: &str) -> Result<String, Error>;
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    agent: AgentSection,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentSection {
    command: Vec<String>,
    timeout_secs: Option<u64>,
    max_output_bytes: Option<usize>,
}

/// The validated `[agent]` section of the user's config.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentConfig {
    /// Program and arguments; never empty, and the program is never blank.
    pub command: Vec<String>,
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

impl AgentConfig {
    /// Parses and validates config text. `origin` names the source in error messages. Fails with
    /// `AgentConfig` for malformed TOML, unknown keys, an empty or blank command, and a timeout
    /// or output cap outside `1..=MAX_*`.
    pub fn from_toml(origin: &str, text: &str) -> Result<Self, Error> {
        let bad = |reason: String| Error::AgentConfig { path: origin.to_string(), reason };
        let file: ConfigFile = toml::from_str(text).map_err(|e| bad(e.to_string()))?;
        let AgentSection { command, timeout_secs, max_output_bytes } = file.agent;
        if command.first().is_none_or(|program| program.trim().is_empty()) {
            return Err(bad("agent.command must name a program".into()));
        }
        let timeout_secs = timeout_secs.unwrap_or(DEFAULT_AGENT_TIMEOUT_SECS);
        if !(1..=MAX_AGENT_TIMEOUT_SECS).contains(&timeout_secs) {
            return Err(bad(format!("agent.timeout_secs is {timeout_secs}, expected 1 to {MAX_AGENT_TIMEOUT_SECS}")));
        }
        let max_output_bytes = max_output_bytes.unwrap_or(DEFAULT_AGENT_MAX_OUTPUT_BYTES);
        if !(1..=MAX_AGENT_MAX_OUTPUT_BYTES).contains(&max_output_bytes) {
            return Err(bad(format!(
                "agent.max_output_bytes is {max_output_bytes}, expected 1 to {MAX_AGENT_MAX_OUTPUT_BYTES}"
            )));
        }
        Ok(Self { command, timeout: Duration::from_secs(timeout_secs), max_output_bytes })
    }

    /// Reads and validates the config file at `path`.
    pub fn load(path: &Path) -> Result<Self, Error> {
        let text = fs::read_to_string(path).map_err(|source| Error::Io { path: path.to_path_buf(), source })?;
        Self::from_toml(&path.display().to_string(), &text)
    }
}

/// Where the user-level config lives: `explicit` when given, else
/// `$XDG_CONFIG_HOME/canvas/config.toml`, else `$HOME/.config/canvas/config.toml`. An empty
/// variable counts as unset. `env` reads one environment variable.
pub fn config_path(explicit: Option<&Path>, env: &dyn Fn(&str) -> Option<OsString>) -> Result<PathBuf, Error> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    let set = |name: &str| env(name).filter(|value| !value.is_empty());
    let base = match (set(XDG_CONFIG_HOME), set(HOME)) {
        (Some(xdg), _) => PathBuf::from(xdg),
        (None, Some(home)) => PathBuf::from(home).join(".config"),
        (None, None) => {
            return Err(Error::Usage(format!(
                "cannot find the agent config: set {XDG_CONFIG_HOME} or {HOME}, or pass --agent-config"
            )));
        }
    };
    Ok(base.join(CONFIG_DIR).join(CONFIG_FILE))
}

/// Runs the configured command in `cwd`: prompt on stdin, answer on stdout. The child inherits
/// this process's environment and permissions, so an agent with write tools can change files; the
/// callers guard what they own (curation rejects a run that touched `.canvas/`).
#[derive(Clone, Debug)]
pub struct CommandRunner {
    config: AgentConfig,
    cwd: PathBuf,
}

impl CommandRunner {
    pub fn new(config: AgentConfig, cwd: PathBuf) -> Self {
        Self { config, cwd }
    }
}

fn tail(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(STDERR_TAIL_BYTES);
    String::from_utf8_lossy(&bytes[start..]).trim().to_string()
}

impl AgentRunner for CommandRunner {
    fn run(&self, prompt: &str) -> Result<String, Error> {
        let (program, args) =
            self.config.command.split_first().ok_or_else(|| Error::InvalidConfig("agent command is empty".into()))?;
        let process = ProcessConfig { timeout: self.config.timeout, max_output_bytes: self.config.max_output_bytes };
        let output = run_process(OsStr::new(program), args, Some(&self.cwd), Some(prompt.as_bytes()), &process)?;
        if output.code != Some(0) {
            return Err(Error::AgentFailed { code: output.code, stderr_tail: tail(&output.stderr) });
        }
        String::from_utf8(output.stdout).map_err(|_| Error::AgentOutputNotUtf8)
    }
}

/// Answers from a script, in order, and remembers every prompt it was asked. For tests.
#[derive(Debug)]
pub struct ReplayRunner {
    answers: Mutex<std::collections::VecDeque<String>>,
    prompts: Mutex<Vec<String>>,
}

impl ReplayRunner {
    pub fn new(answers: Vec<String>) -> Self {
        Self { answers: Mutex::new(answers.into()), prompts: Mutex::new(Vec::new()) }
    }

    /// The prompts received so far, oldest first.
    pub fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

impl AgentRunner for ReplayRunner {
    fn run(&self, prompt: &str) -> Result<String, Error> {
        let mut prompts = self.prompts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        prompts.push(prompt.to_string());
        let index = prompts.len();
        self.answers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .ok_or(Error::ReplayExhausted(index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| OsString::from(*v))
    }

    #[test]
    fn test_config_path_table() {
        type Env = &'static [(&'static str, &'static str)];
        let cases: [(&str, Option<&str>, Env, Option<&str>); 6] = [
            ("explicit wins", Some("/x/c.toml"), &[("XDG_CONFIG_HOME", "/xdg")], Some("/x/c.toml")),
            ("xdg", None, &[("XDG_CONFIG_HOME", "/xdg"), ("HOME", "/home/u")], Some("/xdg/canvas/config.toml")),
            ("home fallback", None, &[("HOME", "/home/u")], Some("/home/u/.config/canvas/config.toml")),
            (
                "empty xdg is unset",
                None,
                &[("XDG_CONFIG_HOME", ""), ("HOME", "/h")],
                Some("/h/.config/canvas/config.toml"),
            ),
            ("nothing set", None, &[], None),
            ("empty home", None, &[("HOME", "")], None),
        ];
        for (name, explicit, env, want) in cases {
            let got = config_path(explicit.map(Path::new), &env_of(env)).ok();
            assert_eq!(got, want.map(PathBuf::from), "{name}");
        }
    }

    #[test]
    fn test_agent_config_table() {
        let ok = |text: &str| AgentConfig::from_toml("t", text).unwrap();
        let defaults = ok("[agent]\ncommand = [\"claude\", \"-p\"]\n");
        assert_eq!(defaults.command, ["claude", "-p"]);
        assert_eq!(defaults.timeout, Duration::from_secs(DEFAULT_AGENT_TIMEOUT_SECS));
        assert_eq!(defaults.max_output_bytes, DEFAULT_AGENT_MAX_OUTPUT_BYTES);
        let custom = ok("[agent]\ncommand = [\"a\"]\ntimeout_secs = 5\nmax_output_bytes = 100\n");
        assert_eq!((custom.timeout, custom.max_output_bytes), (Duration::from_secs(5), 100));

        let bad: [(&str, &str, &str); 9] = [
            ("empty command", "[agent]\ncommand = []\n", "must name a program"),
            ("blank program", "[agent]\ncommand = [\" \"]\n", "must name a program"),
            ("missing command", "[agent]\n", "command"),
            ("missing section", "", "agent"),
            ("zero timeout", "[agent]\ncommand = [\"a\"]\ntimeout_secs = 0\n", "timeout_secs"),
            ("huge timeout", "[agent]\ncommand = [\"a\"]\ntimeout_secs = 999999\n", "timeout_secs"),
            ("zero cap", "[agent]\ncommand = [\"a\"]\nmax_output_bytes = 0\n", "max_output_bytes"),
            ("unknown key", "[agent]\ncommand = [\"a\"]\nmodel = \"x\"\n", "model"),
            ("not toml", "[agent", "TOML"),
        ];
        for (name, text, needle) in bad {
            match AgentConfig::from_toml("t", text) {
                Err(Error::AgentConfig { reason, .. }) => assert!(reason.contains(needle), "{name}: {reason}"),
                other => panic!("{name}: {other:?}"),
            }
        }
    }

    #[test]
    fn test_replay_runner_records_prompts_and_runs_out() {
        let runner = ReplayRunner::new(vec!["a".into(), "b".into()]);
        assert_eq!(runner.run("p1").unwrap(), "a");
        assert_eq!(runner.run("p2").unwrap(), "b");
        assert!(matches!(runner.run("p3"), Err(Error::ReplayExhausted(3))));
        assert_eq!(runner.prompts(), ["p1", "p2", "p3"]);
    }

    fn runner(script: &str, timeout_secs: u64) -> CommandRunner {
        let config = AgentConfig {
            command: vec!["sh".into(), "-c".into(), script.into()],
            timeout: Duration::from_secs(timeout_secs),
            max_output_bytes: 1024,
        };
        CommandRunner::new(config, std::env::temp_dir())
    }

    #[test]
    fn test_command_runner_feeds_stdin_and_returns_stdout() {
        assert_eq!(runner("cat", 10).run("hello").unwrap(), "hello");
        assert_eq!(runner("cat >/dev/null; printf '[]'", 10).run("ignored").unwrap(), "[]");
    }

    #[test]
    fn test_command_runner_nonzero_exit_carries_the_stderr_tail() {
        match runner("cat >/dev/null; echo boom >&2; exit 3", 10).run("p") {
            Err(Error::AgentFailed { code: Some(3), stderr_tail }) => assert_eq!(stderr_tail, "boom"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn test_command_runner_timeout_and_missing_program() {
        let started = std::time::Instant::now();
        assert!(matches!(
            runner("sleep 30", 1).run("p"),
            Err(Error::Extract(canvas_extract::Error::ProcessTimeout { .. }))
        ));
        assert!(started.elapsed() < Duration::from_secs(10));
        let config = AgentConfig {
            command: vec!["/no/such/agent".into()],
            timeout: Duration::from_secs(5),
            max_output_bytes: 10,
        };
        let missing = CommandRunner::new(config, std::env::temp_dir());
        assert!(matches!(missing.run("p"), Err(Error::Extract(canvas_extract::Error::ProcessSpawn { .. }))));
    }

    #[test]
    fn test_command_runner_rejects_non_utf8_output() {
        assert!(matches!(runner("cat >/dev/null; printf '\\377'", 10).run("p"), Err(Error::AgentOutputNotUtf8)));
    }
}
