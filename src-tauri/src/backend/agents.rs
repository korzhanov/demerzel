//! Запуски агентов: статусы run, git worktree (#27), Claude Code CLI (#28),
//! лимит параллелизма / памяти (#29), Ollama (#30), прогон тестов и diff (#31).
//!
//! На каждый баг — отдельный worktree в `~/.orchestrator/worktrees/<project>/<run-id>`
//! с веткой `agent/<run-id>`, чтобы правки агента не попадали в основную ветку.
//! Override корня: `DEMERZEL_WORKTREES_DIR`.
//!
//! Headless-раннер (#28): `claude -p "<prompt>"` в каталоге worktree, таймаут,
//! отмена SIGTERM дереву процессов, промпт из задачи + `CLAUDE.md`.
//! Бинарник: `claude` или `DEMERZEL_CLAUDE_BIN` (для тестов — фейковый скрипт).
//!
//! Параллелизм (#29): по умолчанию 1 агент; перед стартом — свободная память
//! (`vm_stat`), с запасом под Ollama если процесс запущен.
//!
//! Опциональный раннер Ollama (#30): `ollama run <model> "<prompt>"` (по умолчанию
//! `qwen2.5-coder:7b`); выбор в `agents.runner` / UI задачи. Claude остаётся
//! основным путём. Override: `DEMERZEL_OLLAMA_BIN`, `DEMERZEL_OLLAMA_MODEL`.
//!
//! После агента (#31): `commands.test` в worktree, `git diff` к базовой ветке,
//! статус `needs_review` / `failed`.
//!
//! UI ревью (#32): in-memory реестр runs, просмотр diff/лога, accept → команда
//! ручного merge (без git merge), discard → `remove_worktree`.
//!
//! Запуск из задачи (#33): `start_agent_from_task` — статус задачи `in_progress`,
//! worktree + limiter + выбранный раннер + `collect_review` → registry.
//!
//! Автофикс по алерту (#96): режимы `off` / `suggest` / `auto` (`agents.autofix`),
//! запуск из алерта через `backend::autofix` → тот же limiter / worktree / ревью.
//!
//! Реестр CLI (#95): `AgentRunner` (claude/codex/gemini/aider/opencode/cursor_agent/ollama),
//! детект PATH+`--version` в `agent_catalog`, агент по умолчанию и на проект.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::config::{self, resolve_test_command};
use super::tasks::{mark_task_in_progress, Task};

/// Статусы прогона агента (#27–#31). Строки для SQLite / UI: snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    NeedsReview,
    Failed,
    Discarded,
    Accepted,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::NeedsReview => "needs_review",
            Self::Failed => "failed",
            Self::Discarded => "discarded",
            Self::Accepted => "accepted",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "needs_review" => Ok(Self::NeedsReview),
            "failed" => Ok(Self::Failed),
            "discarded" => Ok(Self::Discarded),
            "accepted" => Ok(Self::Accepted),
            other => Err(format!("unknown agent run status '{other}'")),
        }
    }
}

/// Допустимые переходы. Accepted только после NeedsReview: слияние всегда вручную.
pub fn can_transition(from: RunStatus, to: RunStatus) -> bool {
    use RunStatus::*;
    matches!(
        (from, to),
        (Queued, Running)
            | (Running, NeedsReview)
            | (Running, Failed)
            | (NeedsReview, Accepted)
            | (NeedsReview, Discarded)
            | (Failed, Discarded)
            | (Queued, Discarded)
    )
}

/// Переход Running → NeedsReview / Failed по результату тестов (#31).
///
/// Нет `commands.test` или exit 0 → `needs_review`; иначе → `failed`.
pub fn status_after_tests(tests: &TestRunResult) -> RunStatus {
    if tests.skipped || tests.exit_code == Some(0) {
        RunStatus::NeedsReview
    } else {
        RunStatus::Failed
    }
}

/// Лимит параллельных агентов по умолчанию (#29).
pub const DEFAULT_CONCURRENCY: usize = 1;

/// Минимум доступной памяти (МиБ) перед стартом по умолчанию.
pub const DEFAULT_MIN_FREE_MEMORY_MB: u64 = 2048;

/// Запас под Ollama (МиБ), если процесс `ollama` запущен (#29 / #30).
pub const DEFAULT_OLLAMA_RESERVE_MB: u64 = 4096;

/// Модель Ollama по умолчанию (#30).
pub const DEFAULT_OLLAMA_MODEL: &str = "qwen2.5-coder:7b";

/// Таймаут прогона Ollama по умолчанию (как у Claude — 30 мин).
pub const DEFAULT_OLLAMA_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Какой CLI запускать для агента (#28 / #30 / #95). По умолчанию Claude.
///
/// Headless-прогон сейчас у Claude и Ollama; остальные — в реестре (#95)
/// с подсказкой установки / «пока без headless».
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentRunner {
    #[default]
    Claude,
    Codex,
    Gemini,
    Aider,
    Opencode,
    /// Бинарник `agent` (алиас `cursor-agent`); в JSON — `cursor_agent` / `cursor-agent`.
    #[serde(alias = "cursor-agent")]
    CursorAgent,
    Hermes,
    /// Unverified install URL (#140) — сверить docs.x.ai перед продакшеном.
    Grok,
    Ollama,
    /// ACP-агент (https://zed.dev/acp): команда из `settings.agents.acp_command`.
    /// Не входит в `ALL`: это не установка из реестра, а произвольная команда пользователя.
    Acp,
}

impl AgentRunner {
    pub const ALL: &'static [AgentRunner] = &[
        Self::Claude,
        Self::Codex,
        Self::Gemini,
        Self::Aider,
        Self::Opencode,
        Self::CursorAgent,
        Self::Hermes,
        Self::Grok,
        Self::Ollama,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Aider => "aider",
            Self::Opencode => "opencode",
            Self::CursorAgent => "cursor_agent",
            Self::Hermes => "hermes",
            Self::Grok => "grok",
            Self::Ollama => "ollama",
            Self::Acp => "acp",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "gemini" => Ok(Self::Gemini),
            "aider" => Ok(Self::Aider),
            "opencode" | "open_code" => Ok(Self::Opencode),
            "cursor_agent" | "cursor-agent" | "agent" => Ok(Self::CursorAgent),
            "hermes" => Ok(Self::Hermes),
            "grok" => Ok(Self::Grok),
            "ollama" => Ok(Self::Ollama),
            "acp" => Ok(Self::Acp),
            other => Err(format!("unknown agent runner '{other}'")),
        }
    }
}

fn default_max_concurrent() -> usize {
    DEFAULT_CONCURRENCY
}

fn default_min_free_memory_mb() -> u64 {
    DEFAULT_MIN_FREE_MEMORY_MB
}

fn default_ollama_reserve_mb() -> u64 {
    DEFAULT_OLLAMA_RESERVE_MB
}

fn default_ollama_model() -> String {
    DEFAULT_OLLAMA_MODEL.to_string()
}

fn default_agent_runner() -> AgentRunner {
    AgentRunner::Claude
}

/// Режим автофикса по алерту (#96): выкл / предложить / авто.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AutofixMode {
    #[default]
    Off,
    Suggest,
    Auto,
}

impl AutofixMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Suggest => "suggest",
            Self::Auto => "auto",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "disabled" | "none" => Ok(Self::Off),
            "suggest" | "offer" | "ask" => Ok(Self::Suggest),
            "auto" | "automatic" => Ok(Self::Auto),
            other => Err(format!("unknown autofix mode '{other}'")),
        }
    }
}

/// Настройки агентов в `settings.json` → `agents` (#29 / #30 / #96).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsConfig {
    /// Сколько агентов можно держать в Running одновременно.
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
    /// Минимум доступной RAM (МиБ) после вычета запаса Ollama.
    #[serde(default = "default_min_free_memory_mb")]
    pub min_free_memory_mb: u64,
    /// Сколько МиБ резервировать, если `ollama` уже крутится.
    #[serde(default = "default_ollama_reserve_mb")]
    pub ollama_reserve_mb: u64,
    /// Раннер по умолчанию для запуска из задачи (#30). Claude не блокируется.
    #[serde(default = "default_agent_runner")]
    pub runner: AgentRunner,
    /// Модель для `ollama run` (#30).
    #[serde(default = "default_ollama_model")]
    pub ollama_model: String,
    /// Команда ACP-агента, например `gemini --acp`. Запускается через `sh -c` в worktree (раннер `acp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_command: Option<String>,
    /// Автофикс по алерту (#96): `off` / `suggest` / `auto`. По умолчанию выкл.
    #[serde(default)]
    pub autofix: AutofixMode,
    /// Порядок и включение агентов в UI (#140). Пусто → все включены в порядке реестра.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub catalog: Vec<AgentCatalogPref>,
}

/// Запись приоритета агента в settings (#140).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCatalogPref {
    pub runner: AgentRunner,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            max_concurrent: DEFAULT_CONCURRENCY,
            min_free_memory_mb: DEFAULT_MIN_FREE_MEMORY_MB,
            ollama_reserve_mb: DEFAULT_OLLAMA_RESERVE_MB,
            runner: AgentRunner::Claude,
            ollama_model: DEFAULT_OLLAMA_MODEL.to_string(),
            acp_command: None,
            autofix: AutofixMode::Off,
            catalog: Vec::new(),
        }
    }
}

/// Почему задача осталась в `Queued` вместо `Running`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueReason {
    ConcurrencyLimit { running: usize, max: usize },
    InsufficientMemory {
        free_mb: u64,
        required_mb: u64,
        ollama_running: bool,
    },
}

/// Решение лимитера перед стартом агента.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartDecision {
    /// Слот занят — можно переводить Queued → Running.
    Start,
    /// Слот не выдан — оставить в очереди.
    Queue(QueueReason),
}

/// Источник доступной памяти (для тестов подменяется).
pub trait MemoryProbe {
    fn available_mb(&self) -> Result<u64, String>;
}

/// Проверка, запущен ли процесс Ollama (для тестов подменяется).
pub trait OllamaProbe {
    fn is_running(&self) -> bool;
}

/// Чтение доступной RAM через `vm_stat` (free + inactive + speculative).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemMemoryProbe;

impl MemoryProbe for SystemMemoryProbe {
    fn available_mb(&self) -> Result<u64, String> {
        available_memory_mb()
    }
}

/// `pgrep -x ollama` — процесс есть / нет. Не запускает Ollama (#30).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemOllamaProbe;

impl OllamaProbe for SystemOllamaProbe {
    fn is_running(&self) -> bool {
        ollama_process_running()
    }
}

/// Лимитер: concurrency + память (+ запас Ollama).
#[derive(Debug)]
pub struct AgentLimiter<M = SystemMemoryProbe, O = SystemOllamaProbe> {
    config: AgentsConfig,
    running: HashSet<String>,
    memory: M,
    ollama: O,
}

impl AgentLimiter<SystemMemoryProbe, SystemOllamaProbe> {
    pub fn new(config: AgentsConfig) -> Self {
        Self::with_probes(config, SystemMemoryProbe, SystemOllamaProbe)
    }

    pub fn from_defaults() -> Self {
        Self::new(AgentsConfig::default())
    }
}

impl<M: MemoryProbe, O: OllamaProbe> AgentLimiter<M, O> {
    pub fn with_probes(config: AgentsConfig, memory: M, ollama: O) -> Self {
        Self {
            config,
            running: HashSet::new(),
            memory,
            ollama,
        }
    }

    pub fn config(&self) -> &AgentsConfig {
        &self.config
    }

    pub fn running_count(&self) -> usize {
        self.running.len()
    }

    pub fn is_running(&self, run_id: &str) -> bool {
        self.running.contains(run_id)
    }

    /// Сколько МиБ нужно свободно с учётом Ollama.
    pub fn required_free_mb(&self) -> u64 {
        let mut required = self.config.min_free_memory_mb;
        if self.ollama.is_running() {
            required = required.saturating_add(self.config.ollama_reserve_mb);
        }
        required
    }

    /// Пытается занять слот для `run_id`. При отказе — `Queue` (статус Queued).
    pub fn try_acquire(&mut self, run_id: &str) -> Result<StartDecision, String> {
        let run_id = run_id.trim();
        if run_id.is_empty() {
            return Err("run_id must not be empty".into());
        }
        if self.running.contains(run_id) {
            return Ok(StartDecision::Start);
        }

        let max = self.config.max_concurrent;
        if self.running.len() >= max {
            return Ok(StartDecision::Queue(QueueReason::ConcurrencyLimit {
                running: self.running.len(),
                max,
            }));
        }

        let free_mb = self.memory.available_mb()?;
        let ollama_running = self.ollama.is_running();
        let required_mb = if ollama_running {
            self.config
                .min_free_memory_mb
                .saturating_add(self.config.ollama_reserve_mb)
        } else {
            self.config.min_free_memory_mb
        };

        if free_mb < required_mb {
            return Ok(StartDecision::Queue(QueueReason::InsufficientMemory {
                free_mb,
                required_mb,
                ollama_running,
            }));
        }

        self.running.insert(run_id.to_string());
        Ok(StartDecision::Start)
    }

    /// Освобождает слот после завершения / fail / discard.
    pub fn release(&mut self, run_id: &str) {
        self.running.remove(run_id);
    }
}

/// Доступная память (МиБ): pages free + inactive + speculative из `vm_stat`.
pub fn available_memory_mb() -> Result<u64, String> {
    let output = Command::new("vm_stat")
        .output()
        .map_err(|e| format!("vm_stat: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("vm_stat failed: {}", stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_vm_stat_available_mb(&stdout)
}

/// Парсит вывод `vm_stat` → доступные МиБ (для тестов и SystemMemoryProbe).
pub fn parse_vm_stat_available_mb(stdout: &str) -> Result<u64, String> {
    let page_size = parse_vm_stat_page_size(stdout)?;
    let free = parse_vm_stat_pages(stdout, "Pages free")?;
    let inactive = parse_vm_stat_pages(stdout, "Pages inactive")?;
    let speculative = parse_vm_stat_pages(stdout, "Pages speculative").unwrap_or(0);
    let pages = free.saturating_add(inactive).saturating_add(speculative);
    let bytes = pages.saturating_mul(page_size);
    Ok(bytes / (1024 * 1024))
}

fn parse_vm_stat_page_size(stdout: &str) -> Result<u64, String> {
    // "Mach Virtual Memory Statistics: (page size of 16384 bytes)"
    for line in stdout.lines() {
        if let Some(idx) = line.find("page size of ") {
            let rest = &line[idx + "page size of ".len()..];
            let num: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = num.parse::<u64>()
                && n > 0 {
                    return Ok(n);
                }
        }
    }
    // Fallback: sysctl hw.pagesize
    let out = Command::new("sysctl")
        .args(["-n", "hw.pagesize"])
        .output()
        .map_err(|e| format!("sysctl hw.pagesize: {e}"))?;
    if !out.status.success() {
        return Err("cannot determine page size from vm_stat or sysctl".into());
    }
    let s = String::from_utf8_lossy(&out.stdout);
    s.trim()
        .parse::<u64>()
        .map_err(|e| format!("parse hw.pagesize: {e}"))
}

fn parse_vm_stat_pages(stdout: &str, label: &str) -> Result<u64, String> {
    let prefix = format!("{label}:");
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            let digits: String = rest
                .chars()
                .filter(|c| c.is_ascii_digit())
                .collect();
            return digits
                .parse::<u64>()
                .map_err(|e| format!("parse {label}: {e}"));
        }
    }
    Err(format!("vm_stat: missing {label}"))
}

/// Есть ли процесс с именем `ollama` (`pgrep -x`).
pub fn ollama_process_running() -> bool {
    Command::new("pgrep")
        .args(["-x", "ollama"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Созданный worktree: путь, ветка и идентификаторы.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeHandle {
    pub project: String,
    pub run_id: String,
    pub path: PathBuf,
    pub branch: String,
}

/// Имя ветки агента: `agent/<run-id>`.
pub fn branch_name(run_id: &str) -> Result<String, String> {
    validate_segment("run_id", run_id)?;
    Ok(format!("agent/{run_id}"))
}

/// Корень каталога worktree (`~/.orchestrator/worktrees` или `DEMERZEL_WORKTREES_DIR`).
pub fn worktrees_root() -> Result<PathBuf, String> {
    if let Some(override_dir) = std::env::var_os("DEMERZEL_WORKTREES_DIR") {
        return Ok(PathBuf::from(override_dir));
    }
    let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
    Ok(PathBuf::from(home).join(".orchestrator/worktrees"))
}

/// Путь worktree: `<root>/<project>/<run-id>`.
pub fn worktree_path(project: &str, run_id: &str) -> Result<PathBuf, String> {
    validate_segment("project", project)?;
    validate_segment("run_id", run_id)?;
    Ok(worktrees_root()?.join(project).join(run_id))
}

pub(crate) fn validate_segment(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if value.contains('/') || value.contains('\\') || value.contains("..") {
        return Err(format!("{label} must be a single path segment without '..'"));
    }
    if value.starts_with('.') {
        return Err(format!("{label} must not start with '.'"));
    }
    Ok(())
}

fn run_git(repo: &Path, args: &[&str]) -> Result<Output, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .map_err(|e| format!("git {}: {e}", args.first().unwrap_or(&"")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "git {} failed: {}{}",
            args.join(" "),
            stderr.trim(),
            if stdout.trim().is_empty() {
                String::new()
            } else {
                format!(" ({})", stdout.trim())
            }
        ));
    }
    Ok(output)
}

/// Создаёт ветку `agent/<run-id>` и worktree в `~/.orchestrator/worktrees/...`.
///
/// `base_ref` — от чего ветвиться (по умолчанию `HEAD` репозитория проекта).
pub fn create_worktree(
    repo: &Path,
    project: &str,
    run_id: &str,
    base_ref: Option<&str>,
) -> Result<WorktreeHandle, String> {
    let path = worktree_path(project, run_id)?;
    let branch = branch_name(run_id)?;
    let base = base_ref.unwrap_or("HEAD");

    if path.exists() {
        return Err(format!("worktree path already exists: {}", path.display()));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    // Новая ветка + каталог: правки только в worktree, основная ветка не трогается.
    run_git(
        repo,
        &[
            "worktree",
            "add",
            "-b",
            &branch,
            path.to_str().ok_or("worktree path is not UTF-8")?,
            base,
        ],
    )?;

    Ok(WorktreeHandle {
        project: project.to_string(),
        run_id: run_id.to_string(),
        path,
        branch,
    })
}

/// Удаляет worktree и ветку `agent/<run-id>` после завершения или отмены.
pub fn remove_worktree(repo: &Path, project: &str, run_id: &str) -> Result<(), String> {
    let path = worktree_path(project, run_id)?;
    let branch = branch_name(run_id)?;

    if path.exists() {
        run_git(
            repo,
            &[
                "worktree",
                "remove",
                "--force",
                path.to_str().ok_or("worktree path is not UTF-8")?,
            ],
        )?;
    } else {
        // Каталог уже снесён — подчистим запись worktree, если осталась.
        let _ = run_git(repo, &["worktree", "prune"]);
    }

    // Ветка агента больше не нужна; игнор, если уже удалена.
    // LC_ALL=C: проверка текста ошибки ниже не должна зависеть от локали git.
    let delete = Command::new("git")
        .args(["branch", "-D", &branch])
        .env("LC_ALL", "C")
        .current_dir(repo)
        .output()
        .map_err(|e| format!("git branch -D: {e}"))?;
    if !delete.status.success() {
        let stderr = String::from_utf8_lossy(&delete.stderr);
        if !stderr.contains("not found") && !stderr.contains("doesn't exist") {
            return Err(format!("git branch -D {branch} failed: {}", stderr.trim()));
        }
    }

    // Пустой каталог проекта под worktrees — подчистить, если остался.
    if let Some(project_dir) = path.parent() {
        let _ = std::fs::remove_dir(project_dir);
    }

    Ok(())
}

// --- Claude Code CLI headless runner (#28) ---

/// Имя файла правил проекта в корне worktree.
pub const PROJECT_RULES_FILE: &str = "CLAUDE.md";

/// Таймаут прогона Claude по умолчанию (30 минут).
pub const DEFAULT_CLAUDE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Grace после SIGTERM перед SIGKILL при отмене/таймауте.
const CANCEL_GRACE: Duration = Duration::from_secs(2);

/// Путь к бинарнику Claude Code CLI.
pub fn claude_bin() -> PathBuf {
    if let Some(override_bin) = std::env::var_os("DEMERZEL_CLAUDE_BIN") {
        return PathBuf::from(override_bin);
    }
    PathBuf::from("claude")
}

/// Промпт из описания задачи и `CLAUDE.md` в корне worktree (если есть).
pub fn build_prompt(task: &str, worktree: &Path) -> Result<String, String> {
    let task = task.trim();
    if task.is_empty() {
        return Err("task description must not be empty".into());
    }

    let mut parts: Vec<String> = Vec::new();
    let rules_path = worktree.join(PROJECT_RULES_FILE);
    if rules_path.is_file() {
        let rules = std::fs::read_to_string(&rules_path).map_err(|e| {
            format!("read {}: {e}", rules_path.display())
        })?;
        let rules = rules.trim();
        if !rules.is_empty() {
            parts.push(format!("# Project rules\n\n{rules}"));
        }
    }
    parts.push(format!("# Task\n\n{task}"));
    Ok(parts.join("\n\n"))
}

/// Итог headless-прогона Claude CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeRunResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub cancelled: bool,
    pub token_usage: Option<TokenUsage>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
}

impl TokenUsage {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_read_input_tokens + self.cache_creation_input_tokens
    }
}

/// Живой процесс `claude -p`; отмена — SIGTERM всей process group.
pub struct ClaudeHandle {
    child: Option<Child>,
    started: Instant,
    stdout_buf: Arc<Mutex<String>>,
    stderr_buf: Arc<Mutex<String>>,
}

impl ClaudeHandle {
    /// Запускает `claude -p <prompt>` в `worktree` (отдельная process group на Unix).
    #[cfg(unix)]
    pub fn spawn(worktree: &Path, prompt: &str) -> Result<Self, String> {
        use std::os::unix::process::CommandExt;

        if !worktree.is_dir() {
            return Err(format!("worktree is not a directory: {}", worktree.display()));
        }
        if prompt.trim().is_empty() {
            return Err("prompt must not be empty".into());
        }

        let bin = claude_bin();
        let mut cmd = Command::new(&bin);
        cmd.arg("-p")
            .arg(prompt)
            .args(["--output-format", "json"])
            .current_dir(worktree)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        let mut child = cmd.spawn().map_err(|e| {
            format!("spawn {}: {e}", bin.display())
        })?;

        let stdout_buf = Arc::new(Mutex::new(String::new()));
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        if let Some(out) = child.stdout.take() {
            spawn_pipe_reader(out, stdout_buf.clone());
        }
        if let Some(err) = child.stderr.take() {
            spawn_pipe_reader(err, stderr_buf.clone());
        }

        Ok(Self {
            child: Some(child),
            started: Instant::now(),
            stdout_buf,
            stderr_buf,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.id())
    }

    /// SIGTERM дереву процессов (process group); при необходимости SIGKILL.
    #[cfg(unix)]
    pub fn cancel(&mut self) -> Result<(), String> {
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        let pgid = format!("-{}", child.id());
        signal_group(&pgid, "TERM")?;
        let deadline = Instant::now() + CANCEL_GRACE;
        while Instant::now() < deadline {
            if child.try_wait().map_err(|e| e.to_string())?.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if child.try_wait().map_err(|e| e.to_string())?.is_none() {
            let _ = signal_group(&pgid, "KILL");
            let _ = child.wait();
        }
        self.child = None;
        Ok(())
    }

    /// Ждёт завершения, таймаута или флага отмены; собирает stdout/stderr/код/длительность.
    #[cfg(unix)]
    pub fn wait_until(
        &mut self,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> Result<ClaudeRunResult, String> {
        let mut timed_out = false;
        let mut cancelled = false;

        loop {
            if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                cancelled = true;
                self.cancel()?;
                break;
            }
            if Instant::now() >= deadline {
                timed_out = true;
                self.cancel()?;
                break;
            }

            let Some(child) = self.child.as_mut() else {
                break;
            };
            match child.try_wait().map_err(|e| e.to_string())? {
                Some(status) => {
                    let exit_code = status.code();
                    self.child = None;
                    return Ok(self.finish(exit_code, false, false));
                }
                None => thread::sleep(Duration::from_millis(50)),
            }
        }

        // После cancel/timeout процесс уже снят; код выхода обычно отсутствует.
        Ok(self.finish(None, timed_out, cancelled))
    }

    fn finish(
        &self,
        exit_code: Option<i32>,
        timed_out: bool,
        cancelled: bool,
    ) -> ClaudeRunResult {
        // Дать ридерам дочитать хвост пайпа.
        thread::sleep(Duration::from_millis(20));
        let stdout = self
            .stdout_buf
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let stderr = self
            .stderr_buf
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let (stdout, token_usage) = parse_claude_output(&stdout);
        ClaudeRunResult {
            stdout,
            stderr,
            exit_code,
            duration_ms: self.started.elapsed().as_millis() as u64,
            timed_out,
            cancelled,
            token_usage,
        }
    }
}

fn spawn_pipe_reader<R: std::io::Read + Send + 'static>(reader: R, buf: Arc<Mutex<String>>) {
    thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if let Ok(mut g) = buf.lock() {
                        g.push_str(&line);
                    }
                }
                Err(_) => break,
            }
        }
    });
}

#[cfg(unix)]
fn signal_group(pgid: &str, sig: &str) -> Result<(), String> {
    let status = Command::new("kill")
        .arg(format!("-{sig}"))
        .arg("--")
        .arg(pgid)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("kill -{sig}: {e}"))?;
    if !status.success() {
        // Процесс мог уже завершиться — не считаем ошибкой для гонки try_wait.
        return Ok(());
    }
    Ok(())
}

/// Собирает промпт и запускает Claude headless с таймаутом и опциональной отменой.
#[cfg(unix)]
pub fn run_claude(
    worktree: &Path,
    task: &str,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<ClaudeRunResult, String> {
    let prompt = build_prompt(task, worktree)?;
    let mut handle = ClaudeHandle::spawn(worktree, &prompt)?;
    let deadline = Instant::now() + timeout;
    handle.wait_until(deadline, cancel)
}

// --- Ollama CLI runner (#30) ---

/// Путь к бинарнику Ollama.
pub fn ollama_bin() -> PathBuf {
    if let Some(override_bin) = std::env::var_os("DEMERZEL_OLLAMA_BIN") {
        return PathBuf::from(override_bin);
    }
    PathBuf::from("ollama")
}

/// Имя модели: `DEMERZEL_OLLAMA_MODEL` → иначе `DEFAULT_OLLAMA_MODEL`.
pub fn resolve_ollama_model(configured: Option<&str>) -> String {
    if let Ok(env_model) = std::env::var("DEMERZEL_OLLAMA_MODEL") {
        let trimmed = env_model.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    configured
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_OLLAMA_MODEL)
        .to_string()
}

/// Итог headless-прогона Ollama (те же поля, что у Claude).
pub type OllamaRunResult = ClaudeRunResult;

/// Живой процесс `ollama run <model> <prompt>`; отмена — SIGTERM process group.
pub struct OllamaHandle {
    child: Option<Child>,
    started: Instant,
    stdout_buf: Arc<Mutex<String>>,
    stderr_buf: Arc<Mutex<String>>,
}

impl OllamaHandle {
    /// Запускает `ollama run <model> <prompt>` в `worktree`.
    #[cfg(unix)]
    pub fn spawn(worktree: &Path, model: &str, prompt: &str) -> Result<Self, String> {
        use std::os::unix::process::CommandExt;

        if !worktree.is_dir() {
            return Err(format!("worktree is not a directory: {}", worktree.display()));
        }
        let model = model.trim();
        if model.is_empty() {
            return Err("ollama model must not be empty".into());
        }
        if prompt.trim().is_empty() {
            return Err("prompt must not be empty".into());
        }

        let bin = ollama_bin();
        let mut cmd = Command::new(&bin);
        cmd.arg("run")
            .arg("--verbose")
            .arg(model)
            .arg(prompt)
            .current_dir(worktree)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        let mut child = cmd.spawn().map_err(|e| {
            format!("spawn {}: {e}", bin.display())
        })?;

        let stdout_buf = Arc::new(Mutex::new(String::new()));
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        if let Some(out) = child.stdout.take() {
            spawn_pipe_reader(out, stdout_buf.clone());
        }
        if let Some(err) = child.stderr.take() {
            spawn_pipe_reader(err, stderr_buf.clone());
        }

        Ok(Self {
            child: Some(child),
            started: Instant::now(),
            stdout_buf,
            stderr_buf,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.id())
    }

    #[cfg(unix)]
    pub fn cancel(&mut self) -> Result<(), String> {
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        let pgid = format!("-{}", child.id());
        signal_group(&pgid, "TERM")?;
        let deadline = Instant::now() + CANCEL_GRACE;
        while Instant::now() < deadline {
            if child.try_wait().map_err(|e| e.to_string())?.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if child.try_wait().map_err(|e| e.to_string())?.is_none() {
            let _ = signal_group(&pgid, "KILL");
            let _ = child.wait();
        }
        self.child = None;
        Ok(())
    }

    #[cfg(unix)]
    pub fn wait_until(
        &mut self,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> Result<OllamaRunResult, String> {
        let mut timed_out = false;
        let mut cancelled = false;

        loop {
            if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                cancelled = true;
                self.cancel()?;
                break;
            }
            if Instant::now() >= deadline {
                timed_out = true;
                self.cancel()?;
                break;
            }

            let Some(child) = self.child.as_mut() else {
                break;
            };
            match child.try_wait().map_err(|e| e.to_string())? {
                Some(status) => {
                    let exit_code = status.code();
                    self.child = None;
                    return Ok(self.finish(exit_code, false, false));
                }
                None => thread::sleep(Duration::from_millis(50)),
            }
        }

        Ok(self.finish(None, timed_out, cancelled))
    }

    fn finish(
        &self,
        exit_code: Option<i32>,
        timed_out: bool,
        cancelled: bool,
    ) -> OllamaRunResult {
        thread::sleep(Duration::from_millis(20));
        let stdout = self
            .stdout_buf
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let stderr = self
            .stderr_buf
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let token_usage = parse_ollama_usage(&format!("{stdout}\n{stderr}"));
        OllamaRunResult {
            stdout,
            stderr,
            exit_code,
            duration_ms: self.started.elapsed().as_millis() as u64,
            timed_out,
            cancelled,
            token_usage,
        }
    }
}

fn parse_claude_output(stdout: &str) -> (String, Option<TokenUsage>) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(stdout.trim()) else {
        return (stdout.to_string(), None);
    };
    let usage = value.get("usage").or_else(|| value.get("modelUsage"));
    let token_usage = usage.and_then(|usage| {
        let object = usage.as_object()?;
        if let Some(input) = object.get("input_tokens").or_else(|| object.get("inputTokens")) {
            let tokens = TokenUsage {
                input_tokens: input.as_u64().unwrap_or(0),
                output_tokens: object.get("output_tokens").or_else(|| object.get("outputTokens")).and_then(serde_json::Value::as_u64).unwrap_or(0),
                cache_read_input_tokens: object.get("cache_read_input_tokens").or_else(|| object.get("cacheReadInputTokens")).and_then(serde_json::Value::as_u64).unwrap_or(0),
                cache_creation_input_tokens: object.get("cache_creation_input_tokens").or_else(|| object.get("cacheCreationInputTokens")).and_then(serde_json::Value::as_u64).unwrap_or(0),
            };
            return (tokens.total_tokens() > 0).then_some(tokens);
        }
        let mut total = TokenUsage::default();
        for model in object.values() {
            total.input_tokens += model.get("inputTokens").and_then(serde_json::Value::as_u64).unwrap_or(0);
            total.output_tokens += model.get("outputTokens").and_then(serde_json::Value::as_u64).unwrap_or(0);
            total.cache_read_input_tokens += model.get("cacheReadInputTokens").and_then(serde_json::Value::as_u64).unwrap_or(0);
            total.cache_creation_input_tokens += model.get("cacheCreationInputTokens").and_then(serde_json::Value::as_u64).unwrap_or(0);
        }
        (total.total_tokens() > 0).then_some(total)
    });
    let result = value.get("result").and_then(serde_json::Value::as_str).unwrap_or(stdout).to_string();
    (result, token_usage)
}

fn parse_ollama_usage(stderr: &str) -> Option<TokenUsage> {
    let count = |label: &str| -> u64 {
        stderr.lines().find(|line| line.trim_start().starts_with(label))
            .and_then(|line| line.split(':').nth(1))
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    };
    let usage = TokenUsage { input_tokens: count("prompt eval count"), output_tokens: count("eval count"), ..TokenUsage::default() };
    (usage.total_tokens() > 0).then_some(usage)
}

/// Собирает промпт и запускает Ollama headless с таймаутом и опциональной отменой.
#[cfg(unix)]
pub fn run_ollama(
    worktree: &Path,
    task: &str,
    model: &str,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<OllamaRunResult, String> {
    let prompt = build_prompt(task, worktree)?;
    let model = resolve_ollama_model(Some(model));
    let mut handle = OllamaHandle::spawn(worktree, &model, &prompt)?;
    let deadline = Instant::now() + timeout;
    handle.wait_until(deadline, cancel)
}

/// Диспетчер раннера: Claude / Ollama; остальные из реестра (#95) — ошибка с подсказкой.
#[cfg(unix)]
pub fn run_agent_cli(
    runner: AgentRunner,
    worktree: &Path,
    task: &str,
    ollama_model: &str,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    acp_command: Option<&str>,
) -> Result<ClaudeRunResult, String> {
    if let Some(err) = super::agent_catalog::runner_readiness_error(runner, None) {
        return Err(err);
    }
    match runner {
        AgentRunner::Claude => run_claude(worktree, task, timeout, cancel),
        AgentRunner::Ollama => run_ollama(worktree, task, ollama_model, timeout, cancel),
        AgentRunner::Acp => {
            let command = acp_command
                .ok_or("агент acp: не задана команда (settings.json → agents.acp_command)")?;
            let prompt = build_prompt(task, worktree)?;
            super::acp::run_acp(command, worktree, &prompt, timeout, cancel)
        }
        other => Err(format!(
            "агент '{}' обнаружен, но headless-прогон пока не поддержан ({})",
            other.as_str(),
            other.install_hint()
        )),
    }
}

/// Раннер проекта (`orchestrator.json` → `agents.runner`) или из settings (#95).
pub fn resolve_runner_for_project(
    project_path: &Path,
    settings_default: AgentRunner,
) -> AgentRunner {
    config::load_from_dir(project_path)
        .and_then(|cfg| cfg.agents)
        .and_then(|a| a.runner)
        .and_then(|raw| AgentRunner::parse(&raw).ok())
        .unwrap_or(settings_default)
}

// --- Tests + diff after agent (#31) ---

/// Сообщение, когда `commands.test` нет или пусто.
pub const TEST_SKIPPED: &str = "no commands.test; skipped";

/// Итог прогона `commands.test` в каталоге worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRunResult {
    /// Команда из конфига (пустая, если skipped).
    pub command: String,
    pub exit_code: Option<i32>,
    /// Объединённый stdout + stderr.
    pub log: String,
    pub skipped: bool,
    pub duration_ms: u64,
}

/// Пакет для ревью: тесты, diff, следующий статус run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentReviewBundle {
    pub tests: TestRunResult,
    pub diff: String,
    pub base_ref: String,
    pub status: RunStatus,
}

/// Запись run для UI (#32). Persist в SQLite — позже; сейчас in-memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRunRecord {
    pub id: String,
    /// Сегмент пути worktree / имя проекта в оркестраторе.
    pub project: String,
    /// Корень git-репозитория проекта (для merge / discard).
    pub project_path: String,
    pub task_id: Option<String>,
    pub status: RunStatus,
    pub worktree: Option<String>,
    pub base_ref: String,
    /// Какой CLI использовали (#30); отсутствует в старых записях → Claude.
    #[serde(default)]
    pub runner: AgentRunner,
    pub tests: Option<TestRunResult>,
    pub diff: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// Использование токенов, если раннер сообщает метрики.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<TokenUsage>,
    /// Замечания ревьюера (другой агент), если запрошено (#review).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<AgentReview>,
}

/// Ревью: кто ревьюил и текст замечаний.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentReview {
    pub runner: AgentRunner,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<TokenUsage>,
}

/// Результат «принять»: только команда для ручного merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptAgentRunResult {
    pub run_id: String,
    pub status: RunStatus,
    pub merge_command: String,
}

/// Экранирование пути для shell single-quoted (`'a'\''b'`).
pub fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Команда ручного merge ветки агента в репозиторий. Сам merge не выполняется.
pub fn manual_merge_command(repo: &Path, run_id: &str) -> Result<String, String> {
    let branch = branch_name(run_id)?;
    let repo_s = repo
        .to_str()
        .ok_or_else(|| "repo path is not UTF-8".to_string())?;
    Ok(format!(
        "git -C {} merge --no-ff {}",
        shell_single_quote(repo_s),
        branch
    ))
}

/// In-memory реестр agent runs для UI ревью (#32).
#[derive(Debug, Default)]
pub struct AgentRunRegistry {
    runs: HashMap<String, AgentRunRecord>,
}

impl AgentRunRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert(&mut self, record: AgentRunRecord) -> Result<(), String> {
        let id = record.id.trim().to_string();
        if id.is_empty() {
            return Err("run id must not be empty".into());
        }
        validate_segment("project", &record.project)?;
        validate_segment("run_id", &id)?;
        if record.project_path.trim().is_empty() {
            return Err("project_path must not be empty".into());
        }
        let mut row = record;
        row.id = id;
        self.runs.insert(row.id.clone(), row);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&AgentRunRecord> {
        self.runs.get(id)
    }

    /// Список: сначала более свежие (`finished_at` / `started_at` / id).
    pub fn list(&self) -> Vec<AgentRunRecord> {
        let mut rows: Vec<_> = self.runs.values().cloned().collect();
        rows.sort_by(|a, b| {
            let ka = a
                .finished_at
                .as_deref()
                .or(a.started_at.as_deref())
                .unwrap_or(a.id.as_str());
            let kb = b
                .finished_at
                .as_deref()
                .or(b.started_at.as_deref())
                .unwrap_or(b.id.as_str());
            kb.cmp(ka).then_with(|| b.id.cmp(&a.id))
        });
        rows
    }

    /// `needs_review` → `accepted`; возвращает команду merge, git не трогает.
    pub fn accept(&mut self, id: &str) -> Result<AcceptAgentRunResult, String> {
        let run = self
            .runs
            .get_mut(id)
            .ok_or_else(|| format!("agent run not found: {id}"))?;
        if !can_transition(run.status, RunStatus::Accepted) {
            return Err(format!(
                "cannot accept run from status '{}'",
                run.status.as_str()
            ));
        }
        let merge_command = manual_merge_command(Path::new(&run.project_path), &run.id)?;
        run.status = RunStatus::Accepted;
        Ok(AcceptAgentRunResult {
            run_id: run.id.clone(),
            status: run.status,
            merge_command,
        })
    }

    /// `needs_review` / `failed` / `queued` → `discarded` + `remove_worktree`.
    pub fn discard(&mut self, id: &str) -> Result<AgentRunRecord, String> {
        let snapshot = self
            .runs
            .get(id)
            .cloned()
            .ok_or_else(|| format!("agent run not found: {id}"))?;
        if !can_transition(snapshot.status, RunStatus::Discarded) {
            return Err(format!(
                "cannot discard run from status '{}'",
                snapshot.status.as_str()
            ));
        }
        if snapshot.worktree.is_some() {
            remove_worktree(
                Path::new(&snapshot.project_path),
                &snapshot.project,
                &snapshot.id,
            )?;
        }
        let run = self.runs.get_mut(id).expect("run exists after snapshot");
        run.status = RunStatus::Discarded;
        run.worktree = None;
        Ok(run.clone())
    }
}

/// Запускает shell-команду тестов в worktree (`sh -c`).
///
/// `command == None` / пустая → `skipped` без spawn.
pub fn run_project_tests(
    worktree: &Path,
    command: Option<&str>,
) -> Result<TestRunResult, String> {
    if !worktree.is_dir() {
        return Err(format!("worktree is not a directory: {}", worktree.display()));
    }

    let trimmed = command.map(str::trim).filter(|s| !s.is_empty());
    let Some(cmd) = trimmed else {
        return Ok(TestRunResult {
            command: String::new(),
            exit_code: None,
            log: TEST_SKIPPED.to_string(),
            skipped: true,
            duration_ms: 0,
        });
    };

    let started = Instant::now();
    let output = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("run commands.test ({cmd}): {e}"))?;

    let mut log = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        if !log.is_empty() && !log.ends_with('\n') {
            log.push('\n');
        }
        log.push_str(&stderr);
    }

    Ok(TestRunResult {
        command: cmd.to_string(),
        exit_code: output.status.code(),
        log,
        skipped: false,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

/// `git diff` worktree относительно базовой ветки/рефа (включая незакоммиченное).
pub fn capture_diff(worktree: &Path, base_ref: &str) -> Result<String, String> {
    if !worktree.is_dir() {
        return Err(format!("worktree is not a directory: {}", worktree.display()));
    }
    let base = base_ref.trim();
    if base.is_empty() {
        return Err("base_ref must not be empty".into());
    }

    let output = run_git(worktree, &["diff", "--no-ext-diff", "--binary", base])?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Прогон тестов + diff + целевой статус (`needs_review` / `failed`).
pub fn collect_review(
    worktree: &Path,
    test_command: Option<&str>,
    base_ref: &str,
) -> Result<AgentReviewBundle, String> {
    let tests = run_project_tests(worktree, test_command)?;
    let diff = capture_diff(worktree, base_ref)?;
    let status = status_after_tests(&tests);
    debug_assert!(can_transition(RunStatus::Running, status));
    Ok(AgentReviewBundle {
        tests,
        diff,
        base_ref: base_ref.trim().to_string(),
        status,
    })
}

// --- Start agent from task (#33) ---

/// Человекочитаемая причина очереди для UI.
pub fn queue_reason_message(reason: &QueueReason) -> String {
    match reason {
        QueueReason::ConcurrencyLimit { running, max } => {
            format!("concurrency limit: {running}/{max} running")
        }
        QueueReason::InsufficientMemory {
            free_mb,
            required_mb,
            ollama_running,
        } => {
            let ollama = if *ollama_running {
                " (ollama reserve)"
            } else {
                ""
            };
            format!("insufficient memory: {free_mb} MiB free, need {required_mb}{ollama}")
        }
    }
}

/// Сегмент пути worktree из `orchestrator.json` name или basename каталога.
pub fn project_slug(project_path: &Path) -> Result<String, String> {
    if let Some(cfg) = config::load_from_dir(project_path) {
        let name = cfg.name.trim();
        if !name.is_empty() && validate_segment("project", name).is_ok() {
            return Ok(name.to_string());
        }
    }
    let raw = project_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("project path has no name: {}", project_path.display()))?;
    let slug: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    validate_segment("project", &slug)?;
    Ok(slug)
}

/// Уникальный `run_id` (один сегмент пути).
pub fn new_run_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("r{nanos:x}")
}

pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Текст промпта из задачи (title + optional source url).
pub fn task_prompt_text(task: &Task) -> String {
    match task.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        Some(url) => format!("{}\n\nSource: {url}", task.title.trim()),
        None => task.title.trim().to_string(),
    }
}

/// Результат запуска агента из задачи (#33).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartAgentRunResult {
    pub run: AgentRunRecord,
    pub task: Task,
    /// `true`, если limiter не выдал слот — Claude ещё не стартовал.
    pub queued: bool,
    pub queue_reason: Option<String>,
}

/// Параметры `start_agent_from_task` / `prepare_agent_from_task`.
pub struct StartAgentParams<'a, M: MemoryProbe, O: OllamaProbe> {
    pub task: &'a Task,
    pub project_path: &'a Path,
    pub registry: &'a mut AgentRunRegistry,
    pub limiter: &'a mut AgentLimiter<M, O>,
    pub timeout: Duration,
    pub base_ref: Option<&'a str>,
    pub cancel: Option<&'a AtomicBool>,
    /// Зафиксированный run_id (тесты); иначе `new_run_id()`.
    pub run_id: Option<String>,
    /// Раннер CLI (#30); по умолчанию Claude.
    pub runner: AgentRunner,
    /// Модель Ollama, если `runner == Ollama`.
    pub ollama_model: Option<&'a str>,
    /// Команда ACP-агента, если `runner == Acp`.
    pub acp_command: Option<&'a str>,
}

/// Готовит run из задачи: `in_progress`, limiter, worktree при слоте.
/// CLI не запускает — см. `complete_agent_run` / `start_agent_from_task`.
pub fn prepare_agent_from_task<M: MemoryProbe, O: OllamaProbe>(
    task: &Task,
    project_path: &Path,
    registry: &mut AgentRunRegistry,
    limiter: &mut AgentLimiter<M, O>,
    base_ref: Option<&str>,
    run_id: Option<String>,
    runner: AgentRunner,
) -> Result<StartAgentRunResult, String> {
    if task.title.trim().is_empty() {
        return Err("task title must not be empty".into());
    }
    if !project_path.is_dir() {
        return Err(format!(
            "project_path is not a directory: {}",
            project_path.display()
        ));
    }

    let task = mark_task_in_progress(task)?;
    let project = project_slug(project_path)?;
    let id = run_id.unwrap_or_else(new_run_id);
    validate_segment("run_id", &id)?;
    let base = base_ref.unwrap_or("HEAD").trim().to_string();
    if base.is_empty() {
        return Err("base_ref must not be empty".into());
    }

    let mut record = AgentRunRecord {
        id: id.clone(),
        project: project.clone(),
        project_path: project_path
            .to_str()
            .ok_or("project_path is not UTF-8")?
            .to_string(),
        task_id: Some(task.id.clone()),
        status: RunStatus::Queued,
        worktree: None,
        base_ref: base.clone(),
        runner,
        tests: None,
        diff: None,
        started_at: Some(now_rfc3339()),
        finished_at: None,
        token_usage: None,
        review: None,
    };
    registry.upsert(record.clone())?;

    match limiter.try_acquire(&id)? {
        StartDecision::Queue(reason) => {
            return Ok(StartAgentRunResult {
                run: record,
                task,
                queued: true,
                queue_reason: Some(queue_reason_message(&reason)),
            });
        }
        StartDecision::Start => {}
    }

    let handle = match create_worktree(project_path, &project, &id, Some(&base)) {
        Ok(h) => h,
        Err(e) => {
            limiter.release(&id);
            record.status = RunStatus::Failed;
            record.finished_at = Some(now_rfc3339());
            let _ = registry.upsert(record);
            return Err(e);
        }
    };
    record.status = RunStatus::Running;
    record.worktree = Some(handle.path.display().to_string());
    registry.upsert(record.clone())?;

    Ok(StartAgentRunResult {
        run: record,
        task,
        queued: false,
        queue_reason: None,
    })
}

/// Раннер (Claude / Ollama / ACP) + `collect_review` для уже `running` run; освобождает limiter.
#[allow(clippy::too_many_arguments)] // раннер и его параметры передаются по отдельности, см. run_agent_cli
pub fn complete_agent_run<M: MemoryProbe, O: OllamaProbe>(
    run_id: &str,
    task_title_prompt: &str,
    registry: &mut AgentRunRegistry,
    limiter: &mut AgentLimiter<M, O>,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    ollama_model: Option<&str>,
    acp_command: Option<&str>,
) -> Result<AgentRunRecord, String> {
    let snapshot = registry
        .get(run_id)
        .cloned()
        .ok_or_else(|| format!("agent run not found: {run_id}"))?;
    if snapshot.status != RunStatus::Running {
        return Err(format!(
            "complete_agent_run expects running, got '{}'",
            snapshot.status.as_str()
        ));
    }
    let worktree_owned = snapshot
        .worktree
        .clone()
        .ok_or("running run has no worktree")?;
    let project_path_owned = snapshot.project_path.clone();
    let base = snapshot.base_ref.clone();
    let runner = snapshot.runner;
    let model = resolve_ollama_model(ollama_model);

    let mut record = snapshot;
    let result = (|| -> Result<(), String> {
        let worktree_path = Path::new(&worktree_owned);
        let cli = run_agent_cli(
            runner,
            worktree_path,
            task_title_prompt,
            &model,
            timeout,
            cancel,
            acp_command,
        )?;
        record.token_usage = cli.token_usage.clone();
        let cmd_label = runner.as_str();
        if cli.timed_out || cli.cancelled {
            record.status = RunStatus::Failed;
            record.finished_at = Some(now_rfc3339());
            record.tests = Some(TestRunResult {
                command: cmd_label.into(),
                exit_code: cli.exit_code,
                log: format!(
                    "{cmd_label} timed_out={} cancelled={} exit={:?}\n{}{}",
                    cli.timed_out,
                    cli.cancelled,
                    cli.exit_code,
                    cli.stdout,
                    cli.stderr
                ),
                skipped: false,
                duration_ms: cli.duration_ms,
            });
            registry.upsert(record.clone())?;
            return Ok(());
        }

        let test_cmd = config::load_from_dir(Path::new(&project_path_owned))
            .as_ref()
            .and_then(|c| resolve_test_command(&c.commands).map(str::to_string));
        let bundle = collect_review(worktree_path, test_cmd.as_deref(), &base)?;
        // Лог раннера сохраняем в tests.log префиксом, если тесты skipped/есть.
        let mut tests = bundle.tests;
        if !cli.stdout.trim().is_empty() || !cli.stderr.trim().is_empty() {
            let prefix = format!(
                "[{cmd_label} exit={:?} duration_ms={}]\n{}{}\n---\n",
                cli.exit_code, cli.duration_ms, cli.stdout, cli.stderr
            );
            tests.log = format!("{prefix}{}", tests.log);
            if tests.command.is_empty() {
                tests.command = cmd_label.into();
            }
        }
        record.tests = Some(tests);
        record.diff = Some(bundle.diff);
        record.status = bundle.status;
        record.finished_at = Some(now_rfc3339());
        registry.upsert(record.clone())?;
        Ok(())
    })();

    limiter.release(run_id);
    match result {
        Ok(()) => Ok(registry.get(run_id).cloned().unwrap_or(record)),
        Err(e) => {
            record.status = RunStatus::Failed;
            record.finished_at = Some(now_rfc3339());
            let _ = registry.upsert(record);
            Err(e)
        }
    }
}

/// Полный синхронный путь: prepare + complete (тесты).
///
/// Если limiter вернул Queue — CLI не стартует. Accept задачу не закрывает (#33).
pub fn start_agent_from_task<M: MemoryProbe, O: OllamaProbe>(
    params: StartAgentParams<'_, M, O>,
) -> Result<StartAgentRunResult, String> {
    let StartAgentParams {
        task,
        project_path,
        registry,
        limiter,
        timeout,
        base_ref,
        cancel,
        run_id,
        runner,
        ollama_model,
        acp_command,
    } = params;
    let prompt = task_prompt_text(task);
    let prepared = prepare_agent_from_task(
        task,
        project_path,
        registry,
        limiter,
        base_ref,
        run_id,
        runner,
    )?;
    if prepared.queued {
        return Ok(prepared);
    }
    let run = complete_agent_run(
        &prepared.run.id,
        &prompt,
        registry,
        limiter,
        timeout,
        cancel,
        ollama_model,
        acp_command,
    )?;
    Ok(StartAgentRunResult {
        run,
        task: prepared.task,
        queued: false,
        queue_reason: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use RunStatus::*;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    /// Сериализация тестов с `DEMERZEL_WORKTREES_DIR` / env.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn cannot_accept_without_review_inner() {
        assert!(!can_transition(Running, Accepted));
        assert!(can_transition(NeedsReview, Accepted));
    }

    #[test]
    fn cannot_accept_without_review() {
        cannot_accept_without_review_inner();
    }

    #[test]
    fn default_concurrency_is_one() {
        assert_eq!(DEFAULT_CONCURRENCY, 1);
    }

    #[test]
    fn branch_name_format() {
        assert_eq!(branch_name("run-42").unwrap(), "agent/run-42");
        assert!(branch_name("../x").is_err());
        assert!(branch_name("a/b").is_err());
        assert!(branch_name("").is_err());
    }

    #[test]
    fn worktree_path_under_override_root() {
        let _guard = ENV_LOCK.lock().unwrap();
        let root = std::env::temp_dir().join(format!("demerzel-wt-root-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        unsafe { std::env::set_var("DEMERZEL_WORKTREES_DIR", &root) };
        let path = worktree_path("demo", "r1").unwrap();
        assert_eq!(path, root.join("demo").join("r1"));
        unsafe { std::env::remove_var("DEMERZEL_WORKTREES_DIR") };
        let _ = fs::remove_dir_all(&root);
    }

    fn init_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        run_git(dir, &["init"]).unwrap();
        run_git(dir, &["config", "user.email", "test@demerzel.local"]).unwrap();
        run_git(dir, &["config", "user.name", "Demerzel Test"]).unwrap();
        // Без default branch name на старых git.
        let _ = run_git(dir, &["checkout", "-b", "main"]);
        fs::write(dir.join("README.md"), "main\n").unwrap();
        run_git(dir, &["add", "README.md"]).unwrap();
        run_git(dir, &["commit", "-m", "init"]).unwrap();
    }

    fn git_stdout(repo: &Path, args: &[&str]) -> String {
        let out = run_git(repo, args).unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn create_and_remove_worktree_isolates_main() {
        let _guard = ENV_LOCK.lock().unwrap();
        let pid = std::process::id();
        let repo = std::env::temp_dir().join(format!("demerzel-repo-{pid}"));
        let wt_root = std::env::temp_dir().join(format!("demerzel-worktrees-{pid}"));
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
        init_repo(&repo);
        unsafe { std::env::set_var("DEMERZEL_WORKTREES_DIR", &wt_root) };

        let main_before = git_stdout(&repo, &["rev-parse", "HEAD"]);
        let status_before = git_stdout(&repo, &["status", "--porcelain"]);
        assert!(status_before.is_empty(), "repo must be clean before: {status_before}");

        let handle = create_worktree(&repo, "my-app", "run-100", None).unwrap();
        assert!(handle.path.is_dir());
        assert_eq!(handle.branch, "agent/run-100");
        assert_eq!(handle.path, wt_root.join("my-app").join("run-100"));

        // Правка только в worktree.
        fs::write(handle.path.join("agent-change.txt"), "from agent\n").unwrap();
        run_git(&handle.path, &["add", "agent-change.txt"]).unwrap();
        run_git(&handle.path, &["commit", "-m", "agent wip"]).unwrap();

        // Основной каталог и ветка main не изменились.
        let status_main = git_stdout(&repo, &["status", "--porcelain"]);
        assert!(
            status_main.is_empty(),
            "main worktree must stay clean, got: {status_main}"
        );
        assert_eq!(git_stdout(&repo, &["rev-parse", "HEAD"]), main_before);
        assert_eq!(
            git_stdout(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "main"
        );
        assert!(
            !repo.join("agent-change.txt").exists(),
            "agent file must not appear in main worktree"
        );
        // На ветке агента коммит есть.
        assert_ne!(
            git_stdout(&repo, &["rev-parse", "agent/run-100"]),
            main_before
        );

        remove_worktree(&repo, "my-app", "run-100").unwrap();
        assert!(!handle.path.exists());
        let branches = git_stdout(&repo, &["branch", "--list", "agent/run-100"]);
        assert!(branches.is_empty(), "agent branch must be deleted: {branches}");
        assert_eq!(git_stdout(&repo, &["rev-parse", "HEAD"]), main_before);

        unsafe { std::env::remove_var("DEMERZEL_WORKTREES_DIR") };
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
    }

    #[test]
    fn remove_is_idempotent_when_path_missing() {
        let _guard = ENV_LOCK.lock().unwrap();
        let pid = std::process::id();
        let repo = std::env::temp_dir().join(format!("demerzel-repo-rm-{pid}"));
        let wt_root = std::env::temp_dir().join(format!("demerzel-worktrees-rm-{pid}"));
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
        init_repo(&repo);
        unsafe { std::env::set_var("DEMERZEL_WORKTREES_DIR", &wt_root) };

        create_worktree(&repo, "p", "r2", Some("HEAD")).unwrap();
        remove_worktree(&repo, "p", "r2").unwrap();
        // Повторная очистка после отмены не должна падать.
        remove_worktree(&repo, "p", "r2").unwrap();

        unsafe { std::env::remove_var("DEMERZEL_WORKTREES_DIR") };
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
    }

    #[test]
    fn rejects_duplicate_worktree_path() {
        let _guard = ENV_LOCK.lock().unwrap();
        let pid = std::process::id();
        let repo = std::env::temp_dir().join(format!("demerzel-repo-dup-{pid}"));
        let wt_root = std::env::temp_dir().join(format!("demerzel-worktrees-dup-{pid}"));
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
        init_repo(&repo);
        unsafe { std::env::set_var("DEMERZEL_WORKTREES_DIR", &wt_root) };

        create_worktree(&repo, "p", "same", None).unwrap();
        let err = create_worktree(&repo, "p", "same", None).unwrap_err();
        assert!(err.contains("already exists"), "{err}");

        remove_worktree(&repo, "p", "same").unwrap();
        unsafe { std::env::remove_var("DEMERZEL_WORKTREES_DIR") };
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
    }

    #[test]
    fn build_prompt_task_only_without_rules() {
        let dir = std::env::temp_dir().join(format!("demerzel-prompt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let prompt = build_prompt("  Fix the flaky test  ", &dir).unwrap();
        assert_eq!(prompt, "# Task\n\nFix the flaky test");
        assert!(build_prompt("   ", &dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_prompt_includes_claude_md() {
        let dir = std::env::temp_dir().join(format!("demerzel-prompt-rules-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("CLAUDE.md"), "Use bun, not npm.\n").unwrap();
        let prompt = build_prompt("Add logout button", &dir).unwrap();
        assert!(prompt.starts_with("# Project rules\n\nUse bun, not npm."));
        assert!(prompt.contains("# Task\n\nAdd logout button"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Пишет исполняемый фейковый `claude` и выставляет `DEMERZEL_CLAUDE_BIN`.
    fn install_fake_claude(dir: &Path, body: &str) -> PathBuf {
        let bin = dir.join("fake-claude");
        fs::write(&bin, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&bin, perms).unwrap();
        }
        unsafe { std::env::set_var("DEMERZEL_CLAUDE_BIN", &bin) };
        bin
    }

    #[test]
    #[cfg(unix)]
    fn claude_runner_collects_stdout_and_exit() {
        let _guard = ENV_LOCK.lock().unwrap();
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("demerzel-claude-ok-{pid}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        install_fake_claude(
            &dir,
            "#!/bin/sh\necho \"args:$*\"\necho hi-from-claude\nexit 0\n",
        );
        fs::write(dir.join("CLAUDE.md"), "Be concise.\n").unwrap();

        let result = run_claude(
            &dir,
            "Say hello",
            Duration::from_secs(5),
            None,
        )
        .unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(!result.timed_out);
        assert!(!result.cancelled);
        assert!(result.stdout.contains("hi-from-claude"), "{}", result.stdout);
        assert!(result.stdout.contains("-p"), "{}", result.stdout);
        assert!(result.duration_ms < 5000);

        unsafe { std::env::remove_var("DEMERZEL_CLAUDE_BIN") };
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn claude_runner_times_out_and_kills() {
        let _guard = ENV_LOCK.lock().unwrap();
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("demerzel-claude-to-{pid}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        install_fake_claude(&dir, "#!/bin/sh\nsleep 30\n");

        let started = Instant::now();
        let result = run_claude(
            &dir,
            "slow task",
            Duration::from_millis(300),
            None,
        )
        .unwrap();
        assert!(result.timed_out);
        assert!(!result.cancelled);
        assert!(started.elapsed() < Duration::from_secs(5));

        unsafe { std::env::remove_var("DEMERZEL_CLAUDE_BIN") };
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn claude_runner_cancel_via_flag() {
        let _guard = ENV_LOCK.lock().unwrap();
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("demerzel-claude-cancel-{pid}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        install_fake_claude(&dir, "#!/bin/sh\nsleep 30\n");

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_flag = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            cancel_flag.store(true, Ordering::SeqCst);
        });

        let started = Instant::now();
        let result = run_claude(
            &dir,
            "cancel me",
            Duration::from_secs(30),
            Some(cancel.as_ref()),
        )
        .unwrap();
        assert!(result.cancelled);
        assert!(!result.timed_out);
        assert!(started.elapsed() < Duration::from_secs(5));

        unsafe { std::env::remove_var("DEMERZEL_CLAUDE_BIN") };
        let _ = fs::remove_dir_all(&dir);
    }

    // --- concurrency + memory (#29) ---

    #[derive(Clone)]
    pub(crate) struct FixedMemory(pub(crate) u64);
    impl MemoryProbe for FixedMemory {
        fn available_mb(&self) -> Result<u64, String> {
            Ok(self.0)
        }
    }

    #[derive(Clone)]
    pub(crate) struct FixedOllama(pub(crate) bool);
    impl OllamaProbe for FixedOllama {
        fn is_running(&self) -> bool {
            self.0
        }
    }

    fn limiter(max: usize, free_mb: u64, ollama: bool) -> AgentLimiter<FixedMemory, FixedOllama> {
        let cfg = AgentsConfig {
            max_concurrent: max,
            min_free_memory_mb: 2048,
            ollama_reserve_mb: 4096,
            ..AgentsConfig::default()
        };
        AgentLimiter::with_probes(cfg, FixedMemory(free_mb), FixedOllama(ollama))
    }

    #[test]
    fn agents_config_defaults() {
        let cfg = AgentsConfig::default();
        assert_eq!(cfg.max_concurrent, 1);
        assert_eq!(cfg.min_free_memory_mb, 2048);
        assert_eq!(cfg.ollama_reserve_mb, 4096);
        assert_eq!(cfg.runner, AgentRunner::Claude);
        assert_eq!(cfg.ollama_model, DEFAULT_OLLAMA_MODEL);
        assert_eq!(cfg.autofix, AutofixMode::Off);
    }

    #[test]
    fn concurrency_limit_queues_second_agent() {
        let mut gate = limiter(1, 16_000, false);
        assert_eq!(gate.try_acquire("a").unwrap(), StartDecision::Start);
        assert_eq!(gate.running_count(), 1);
        match gate.try_acquire("b").unwrap() {
            StartDecision::Queue(QueueReason::ConcurrencyLimit { running, max }) => {
                assert_eq!(running, 1);
                assert_eq!(max, 1);
            }
            other => panic!("expected concurrency queue, got {other:?}"),
        }
        gate.release("a");
        assert_eq!(gate.try_acquire("b").unwrap(), StartDecision::Start);
        assert!(gate.is_running("b"));
    }

    #[test]
    fn concurrency_allows_up_to_max() {
        let mut gate = limiter(2, 16_000, false);
        assert_eq!(gate.try_acquire("a").unwrap(), StartDecision::Start);
        assert_eq!(gate.try_acquire("b").unwrap(), StartDecision::Start);
        assert!(matches!(
            gate.try_acquire("c").unwrap(),
            StartDecision::Queue(QueueReason::ConcurrencyLimit { max: 2, .. })
        ));
    }

    #[test]
    fn low_memory_queues_even_with_free_slot() {
        let mut gate = limiter(2, 500, false);
        match gate.try_acquire("a").unwrap() {
            StartDecision::Queue(QueueReason::InsufficientMemory {
                free_mb,
                required_mb,
                ollama_running,
            }) => {
                assert_eq!(free_mb, 500);
                assert_eq!(required_mb, 2048);
                assert!(!ollama_running);
            }
            other => panic!("expected memory queue, got {other:?}"),
        }
        assert_eq!(gate.running_count(), 0);
    }

    #[test]
    fn ollama_reserve_raises_memory_requirement() {
        // 5000 >= 2048, но с Ollama нужно 2048+4096=6144.
        let mut gate = limiter(1, 5000, true);
        match gate.try_acquire("a").unwrap() {
            StartDecision::Queue(QueueReason::InsufficientMemory {
                required_mb,
                ollama_running,
                ..
            }) => {
                assert_eq!(required_mb, 6144);
                assert!(ollama_running);
            }
            other => panic!("expected ollama memory queue, got {other:?}"),
        }
        let mut ok = limiter(1, 7000, true);
        assert_eq!(ok.try_acquire("a").unwrap(), StartDecision::Start);
        assert_eq!(ok.required_free_mb(), 6144);
    }

    #[test]
    fn parse_vm_stat_fixture() {
        let sample = "\
Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                               1024.
Pages active:                             10000.
Pages inactive:                           2048.
Pages speculative:                         512.
Pages wired down:                         9000.
";
        // (1024+2048+512)*16384 / 1MiB = 3584*16384/1048576 = 56
        assert_eq!(parse_vm_stat_available_mb(sample).unwrap(), 56);
    }

    #[test]
    #[cfg(unix)]
    fn system_memory_probe_returns_positive() {
        let mb = available_memory_mb().unwrap();
        assert!(mb > 0, "expected positive free memory, got {mb}");
    }

    #[test]
    fn try_acquire_rejects_empty_run_id() {
        let mut gate = limiter(1, 16_000, false);
        assert!(gate.try_acquire("").is_err());
        assert!(gate.try_acquire("  ").is_err());
    }

    #[test]
    fn reacquire_same_run_id_is_idempotent() {
        let mut gate = limiter(1, 16_000, false);
        assert_eq!(gate.try_acquire("same").unwrap(), StartDecision::Start);
        assert_eq!(gate.try_acquire("same").unwrap(), StartDecision::Start);
        assert_eq!(gate.running_count(), 1);
    }

    // --- tests + diff (#31) ---

    #[test]
    fn run_status_roundtrip_snake_case() {
        for s in [
            Queued,
            Running,
            NeedsReview,
            Failed,
            Discarded,
            Accepted,
        ] {
            assert_eq!(RunStatus::parse(s.as_str()).unwrap(), s);
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(json, format!("\"{}\"", s.as_str()));
            assert_eq!(serde_json::from_str::<RunStatus>(&json).unwrap(), s);
        }
        assert!(RunStatus::parse("NeedsReview").is_err());
        assert!(RunStatus::parse("").is_err());
    }

    #[test]
    fn status_after_tests_maps_exit_and_skip() {
        let skip = TestRunResult {
            command: String::new(),
            exit_code: None,
            log: TEST_SKIPPED.to_string(),
            skipped: true,
            duration_ms: 0,
        };
        assert_eq!(status_after_tests(&skip), NeedsReview);
        assert!(can_transition(Running, NeedsReview));

        let ok = TestRunResult {
            command: "bun test".into(),
            exit_code: Some(0),
            log: "ok\n".into(),
            skipped: false,
            duration_ms: 10,
        };
        assert_eq!(status_after_tests(&ok), NeedsReview);

        let fail = TestRunResult {
            command: "bun test".into(),
            exit_code: Some(1),
            log: "fail\n".into(),
            skipped: false,
            duration_ms: 10,
        };
        assert_eq!(status_after_tests(&fail), Failed);
        assert!(can_transition(Running, Failed));
    }

    #[test]
    fn run_project_tests_skips_without_command() {
        let dir = std::env::temp_dir().join(format!("demerzel-test-skip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let r = run_project_tests(&dir, None).unwrap();
        assert!(r.skipped);
        assert_eq!(r.log, TEST_SKIPPED);
        assert!(r.exit_code.is_none());
        let blank = run_project_tests(&dir, Some("  ")).unwrap();
        assert!(blank.skipped);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_project_tests_captures_exit_and_log() {
        let dir = std::env::temp_dir().join(format!("demerzel-test-run-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let r = run_project_tests(&dir, Some("echo hello-out; echo hello-err >&2; exit 7")).unwrap();
        assert!(!r.skipped);
        assert_eq!(r.exit_code, Some(7));
        assert!(r.log.contains("hello-out"), "{}", r.log);
        assert!(r.log.contains("hello-err"), "{}", r.log);
        assert_eq!(r.command, "echo hello-out; echo hello-err >&2; exit 7");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_diff_relative_to_base() {
        let _guard = ENV_LOCK.lock().unwrap();
        let pid = std::process::id();
        let repo = std::env::temp_dir().join(format!("demerzel-diff-repo-{pid}"));
        let wt_root = std::env::temp_dir().join(format!("demerzel-diff-wt-{pid}"));
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
        init_repo(&repo);
        unsafe { std::env::set_var("DEMERZEL_WORKTREES_DIR", &wt_root) };

        let handle = create_worktree(&repo, "app", "diff-1", Some("main")).unwrap();
        fs::write(handle.path.join("agent-change.txt"), "from agent\n").unwrap();
        run_git(&handle.path, &["add", "agent-change.txt"]).unwrap();
        run_git(&handle.path, &["commit", "-m", "agent change"]).unwrap();
        fs::write(handle.path.join("README.md"), "main\nagent edit\n").unwrap();

        let diff = capture_diff(&handle.path, "main").unwrap();
        assert!(
            diff.contains("agent-change.txt") || diff.contains("from agent"),
            "expected new file in diff: {diff}"
        );
        assert!(
            diff.contains("agent edit") || diff.contains("README.md"),
            "expected working-tree edit in diff: {diff}"
        );

        let bundle = collect_review(&handle.path, Some("exit 0"), "main").unwrap();
        assert_eq!(bundle.status, NeedsReview);
        assert!(!bundle.diff.is_empty());
        assert_eq!(bundle.tests.exit_code, Some(0));

        let failed = collect_review(&handle.path, Some("exit 2"), "main").unwrap();
        assert_eq!(failed.status, Failed);

        remove_worktree(&repo, "app", "diff-1").unwrap();
        unsafe { std::env::remove_var("DEMERZEL_WORKTREES_DIR") };
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
    }

    fn sample_review_record(repo: &Path, project: &str, run_id: &str, wt: &Path) -> AgentRunRecord {
        AgentRunRecord {
            id: run_id.to_string(),
            project: project.to_string(),
            project_path: repo.display().to_string(),
            task_id: Some("task-1".into()),
            status: NeedsReview,
            worktree: Some(wt.display().to_string()),
            base_ref: "main".into(),
            runner: AgentRunner::Claude,
            tests: Some(TestRunResult {
                command: "exit 0".into(),
                exit_code: Some(0),
                log: "ok\n".into(),
                skipped: false,
                duration_ms: 1,
            }),
            diff: Some("diff --git a/x b/x\n".into()),
            started_at: Some("2026-10-30T10:00:00Z".into()),
            finished_at: Some("2026-10-30T10:05:00Z".into()),
            token_usage: None,
            review: None,
        }
    }

    #[test]
    fn manual_merge_command_quotes_path() {
        let cmd = manual_merge_command(Path::new("/tmp/demo's"), "run-1").unwrap();
        assert_eq!(
            cmd,
            "git -C '/tmp/demo'\\''s' merge --no-ff agent/run-1"
        );
    }

    #[test]
    fn registry_accept_shows_merge_command_without_removing_worktree() {
        let _guard = ENV_LOCK.lock().unwrap();
        let repo = std::env::temp_dir().join(format!("demerzel-ui-acc-{}", std::process::id()));
        let wt_root = std::env::temp_dir().join(format!("demerzel-ui-acc-wt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
        init_repo(&repo);
        unsafe { std::env::set_var("DEMERZEL_WORKTREES_DIR", &wt_root) };
        let handle = create_worktree(&repo, "app", "acc-1", Some("main")).unwrap();
        fs::write(handle.path.join("note.txt"), "n\n").unwrap();

        let mut reg = AgentRunRegistry::new();
        reg.upsert(sample_review_record(&repo, "app", "acc-1", &handle.path))
            .unwrap();

        let accepted = reg.accept("acc-1").unwrap();
        assert_eq!(accepted.status, Accepted);
        assert!(accepted.merge_command.contains("merge --no-ff agent/acc-1"));
        assert!(handle.path.is_dir(), "accept must not remove worktree");
        assert_eq!(reg.get("acc-1").unwrap().status, Accepted);
        assert!(reg.accept("acc-1").is_err());

        remove_worktree(&repo, "app", "acc-1").unwrap();
        unsafe { std::env::remove_var("DEMERZEL_WORKTREES_DIR") };
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
    }

    #[test]
    fn registry_discard_removes_worktree() {
        let _guard = ENV_LOCK.lock().unwrap();
        let repo = std::env::temp_dir().join(format!("demerzel-ui-disc-{}", std::process::id()));
        let wt_root = std::env::temp_dir().join(format!("demerzel-ui-disc-wt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
        init_repo(&repo);
        unsafe { std::env::set_var("DEMERZEL_WORKTREES_DIR", &wt_root) };
        let handle = create_worktree(&repo, "app", "disc-1", Some("main")).unwrap();
        let wt_path = handle.path.clone();

        let mut reg = AgentRunRegistry::new();
        reg.upsert(sample_review_record(&repo, "app", "disc-1", &wt_path))
            .unwrap();
        let discarded = reg.discard("disc-1").unwrap();
        assert_eq!(discarded.status, Discarded);
        assert!(discarded.worktree.is_none());
        assert!(!wt_path.exists());
        assert!(reg.discard("disc-1").is_err());

        unsafe { std::env::remove_var("DEMERZEL_WORKTREES_DIR") };
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
    }

    #[test]
    fn registry_list_orders_newest_first() {
        let mut reg = AgentRunRegistry::new();
        let mut older = sample_review_record(Path::new("/tmp/r"), "app", "old", Path::new("/tmp/w1"));
        older.finished_at = Some("2026-10-30T09:00:00Z".into());
        older.worktree = None;
        let mut newer = sample_review_record(Path::new("/tmp/r"), "app", "new", Path::new("/tmp/w2"));
        newer.finished_at = Some("2026-10-30T11:00:00Z".into());
        newer.worktree = None;
        reg.upsert(older).unwrap();
        reg.upsert(newer).unwrap();
        let ids: Vec<_> = reg.list().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, vec!["new".to_string(), "old".to_string()]);
    }

    fn always_free_limiter() -> AgentLimiter<FixedMemory, FixedOllama> {
        AgentLimiter::with_probes(
            AgentsConfig {
                max_concurrent: 2,
                min_free_memory_mb: 1,
                ollama_reserve_mb: 0,
                ..AgentsConfig::default()
            },
            FixedMemory(8192),
            FixedOllama(false),
        )
    }

    /// Пишет исполняемый фейковый `ollama` и выставляет `DEMERZEL_OLLAMA_BIN`.
    fn install_fake_ollama(dir: &Path, body: &str) -> PathBuf {
        let bin = dir.join("fake-ollama");
        fs::write(&bin, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&bin, perms).unwrap();
        }
        unsafe { std::env::set_var("DEMERZEL_OLLAMA_BIN", &bin) };
        bin
    }

    #[test]
    fn agent_runner_parse_and_default() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var("DEMERZEL_OLLAMA_MODEL") };
        assert_eq!(AgentRunner::default(), AgentRunner::Claude);
        assert_eq!(AgentRunner::parse("ollama").unwrap(), AgentRunner::Ollama);
        assert_eq!(AgentRunner::parse("acp").unwrap(), AgentRunner::Acp);
        assert_eq!(AgentRunner::parse("Claude").unwrap(), AgentRunner::Claude);
        assert_eq!(
            AgentRunner::parse("cursor-agent").unwrap(),
            AgentRunner::CursorAgent
        );
        assert_eq!(AgentRunner::parse("codex").unwrap(), AgentRunner::Codex);
        assert!(AgentRunner::parse("gpt").is_err());
        assert_eq!(AgentRunner::ALL.len(), 9);
        assert_eq!(DEFAULT_OLLAMA_MODEL, "qwen2.5-coder:7b");
        assert_eq!(
            resolve_ollama_model(Some("  custom:tag  ")),
            "custom:tag"
        );
        assert_eq!(resolve_ollama_model(None), DEFAULT_OLLAMA_MODEL);
    }

    #[test]
    fn resolve_runner_prefers_orchestrator_json() {
        let dir = std::env::temp_dir().join(format!(
            "demerzel-runner-project-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("orchestrator.json"),
            r#"{ "name": "demo", "type": "app", "agents": { "runner": "ollama" } }"#,
        )
        .unwrap();
        assert_eq!(
            resolve_runner_for_project(&dir, AgentRunner::Claude),
            AgentRunner::Ollama
        );
        let empty = std::env::temp_dir().join(format!(
            "demerzel-runner-empty-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&empty);
        fs::create_dir_all(&empty).unwrap();
        assert_eq!(
            resolve_runner_for_project(&empty, AgentRunner::Codex),
            AgentRunner::Codex
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    #[cfg(unix)]
    fn ollama_runner_collects_stdout_and_exit() {
        let _guard = ENV_LOCK.lock().unwrap();
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("demerzel-ollama-ok-{pid}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        install_fake_ollama(
            &dir,
            "#!/bin/sh\necho \"args:$*\"\necho hi-from-ollama\nexit 0\n",
        );
        fs::write(dir.join("CLAUDE.md"), "Be concise.\n").unwrap();

        let result = run_ollama(
            &dir,
            "Say hello",
            DEFAULT_OLLAMA_MODEL,
            Duration::from_secs(5),
            None,
        )
        .unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(!result.timed_out);
        assert!(!result.cancelled);
        assert!(result.stdout.contains("hi-from-ollama"), "{}", result.stdout);
        assert!(result.stdout.contains("run"), "{}", result.stdout);
        assert!(result.stdout.contains(DEFAULT_OLLAMA_MODEL), "{}", result.stdout);
        assert!(result.duration_ms < 5000);

        unsafe { std::env::remove_var("DEMERZEL_OLLAMA_BIN") };
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn ollama_runner_times_out_and_kills() {
        let _guard = ENV_LOCK.lock().unwrap();
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("demerzel-ollama-to-{pid}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        install_fake_ollama(&dir, "#!/bin/sh\nsleep 30\n");

        let started = Instant::now();
        let result = run_ollama(
            &dir,
            "slow task",
            "tiny",
            Duration::from_millis(300),
            None,
        )
        .unwrap();
        assert!(result.timed_out);
        assert!(!result.cancelled);
        assert!(started.elapsed() < Duration::from_secs(5));

        unsafe { std::env::remove_var("DEMERZEL_OLLAMA_BIN") };
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn start_agent_from_task_runs_pipeline_and_marks_todo() {
        let _guard = ENV_LOCK.lock().unwrap();
        let pid = std::process::id();
        let repo = std::env::temp_dir().join(format!("demerzel-start-repo-{pid}"));
        let wt_root = std::env::temp_dir().join(format!("demerzel-start-wt-{pid}"));
        let fake_dir = std::env::temp_dir().join(format!("demerzel-start-fake-{pid}"));
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
        let _ = fs::remove_dir_all(&fake_dir);
        init_repo(&repo);
        fs::write(
            repo.join("orchestrator.json"),
            r#"{"name":"demo-app","type":"app","commands":{"test":"exit 0"}}"#,
        )
        .unwrap();
        let todo_path = repo.join("TODO.md");
        fs::write(&todo_path, "- [ ] Fix flaky test\n").unwrap();
        unsafe { std::env::set_var("DEMERZEL_WORKTREES_DIR", &wt_root) };
        fs::create_dir_all(&fake_dir).unwrap();
        install_fake_claude(
            &fake_dir,
            "#!/bin/sh\nset -e\necho agent-ok\nprintf 'from agent\\n' > agent-out.txt\ngit add agent-out.txt\ngit -c user.email=t@t -c user.name=t commit -m agent-wip\nexit 0\n",
        );

        let task = Task {
            id: format!("{}:todo:1", repo.display()),
            project: repo.display().to_string(),
            title: "Fix flaky test".into(),
            status: super::super::tasks::TaskStatus::Todo,
            source: "todo".into(),
            url: Some(todo_path.display().to_string()),
        };
        let mut reg = AgentRunRegistry::new();
        let mut limiter = always_free_limiter();
        let result = start_agent_from_task(StartAgentParams {
            task: &task,
            project_path: &repo,
            registry: &mut reg,
            limiter: &mut limiter,
            timeout: Duration::from_secs(5),
            base_ref: Some("main"),
            cancel: None,
            run_id: Some("start-1".into()),
            runner: AgentRunner::Claude,
            ollama_model: None,
            acp_command: None,
        })
        .unwrap();

        assert!(!result.queued);
        assert_eq!(result.task.status, super::super::tasks::TaskStatus::InProgress);
        assert_eq!(result.run.status, NeedsReview);
        assert_eq!(result.run.runner, AgentRunner::Claude);
        assert_eq!(result.run.project, "demo-app");
        assert!(result.run.diff.as_ref().is_some_and(|d| d.contains("agent-out")));
        assert!(fs::read_to_string(&todo_path).unwrap().contains("- [~]"));
        assert_eq!(reg.get("start-1").unwrap().status, NeedsReview);
        assert_eq!(limiter.running_count(), 0);

        remove_worktree(&repo, "demo-app", "start-1").unwrap();
        unsafe { std::env::remove_var("DEMERZEL_WORKTREES_DIR") };
        unsafe { std::env::remove_var("DEMERZEL_CLAUDE_BIN") };
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
        let _ = fs::remove_dir_all(&fake_dir);
    }

    #[test]
    #[cfg(unix)]
    fn start_agent_from_task_with_ollama_runner() {
        let _guard = ENV_LOCK.lock().unwrap();
        let pid = std::process::id();
        let repo = std::env::temp_dir().join(format!("demerzel-start-ollama-{pid}"));
        let wt_root = std::env::temp_dir().join(format!("demerzel-start-ollama-wt-{pid}"));
        let fake_dir = std::env::temp_dir().join(format!("demerzel-start-ollama-fake-{pid}"));
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
        let _ = fs::remove_dir_all(&fake_dir);
        init_repo(&repo);
        fs::write(
            repo.join("orchestrator.json"),
            r#"{"name":"ollama-app","type":"app","commands":{"test":"exit 0"}}"#,
        )
        .unwrap();
        let todo_path = repo.join("TODO.md");
        fs::write(&todo_path, "- [ ] Simple fix\n").unwrap();
        unsafe { std::env::set_var("DEMERZEL_WORKTREES_DIR", &wt_root) };
        fs::create_dir_all(&fake_dir).unwrap();
        install_fake_ollama(
            &fake_dir,
            "#!/bin/sh\necho ollama-suggestion\nexit 0\n",
        );

        let task = Task {
            id: format!("{}:todo:1", repo.display()),
            project: repo.display().to_string(),
            title: "Simple fix".into(),
            status: super::super::tasks::TaskStatus::Todo,
            source: "todo".into(),
            url: Some(todo_path.display().to_string()),
        };
        let mut reg = AgentRunRegistry::new();
        let mut limiter = always_free_limiter();
        let result = start_agent_from_task(StartAgentParams {
            task: &task,
            project_path: &repo,
            registry: &mut reg,
            limiter: &mut limiter,
            timeout: Duration::from_secs(5),
            base_ref: Some("main"),
            cancel: None,
            run_id: Some("ollama-1".into()),
            runner: AgentRunner::Ollama,
            ollama_model: Some(DEFAULT_OLLAMA_MODEL),
            acp_command: None,
        })
        .unwrap();

        assert!(!result.queued);
        assert_eq!(result.run.runner, AgentRunner::Ollama);
        assert_eq!(result.run.status, NeedsReview);
        assert!(result
            .run
            .tests
            .as_ref()
            .is_some_and(|t| t.log.contains("ollama-suggestion")));
        assert_eq!(result.task.status, super::super::tasks::TaskStatus::InProgress);

        remove_worktree(&repo, "ollama-app", "ollama-1").unwrap();
        unsafe { std::env::remove_var("DEMERZEL_WORKTREES_DIR") };
        unsafe { std::env::remove_var("DEMERZEL_OLLAMA_BIN") };
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
        let _ = fs::remove_dir_all(&fake_dir);
    }

    #[test]
    fn start_agent_from_task_queues_when_memory_low() {
        let _guard = ENV_LOCK.lock().unwrap();
        let pid = std::process::id();
        let repo = std::env::temp_dir().join(format!("demerzel-start-q-{pid}"));
        let _ = fs::remove_dir_all(&repo);
        init_repo(&repo);
        let todo_path = repo.join("TODO.md");
        fs::write(&todo_path, "- [ ] Queued task\n").unwrap();

        let task = Task {
            id: format!("{}:todo:1", repo.display()),
            project: repo.display().to_string(),
            title: "Queued task".into(),
            status: super::super::tasks::TaskStatus::Todo,
            source: "todo".into(),
            url: Some(todo_path.display().to_string()),
        };
        let mut reg = AgentRunRegistry::new();
        let mut limiter = AgentLimiter::with_probes(
            AgentsConfig {
                max_concurrent: 1,
                min_free_memory_mb: 4096,
                ollama_reserve_mb: 0,
                ..AgentsConfig::default()
            },
            FixedMemory(100),
            FixedOllama(false),
        );
        let result = start_agent_from_task(StartAgentParams {
            task: &task,
            project_path: &repo,
            registry: &mut reg,
            limiter: &mut limiter,
            timeout: Duration::from_secs(1),
            base_ref: Some("main"),
            cancel: None,
            run_id: Some("queued-1".into()),
            runner: AgentRunner::Claude,
            ollama_model: None,
            acp_command: None,
        })
        .unwrap();

        assert!(result.queued);
        assert_eq!(result.run.status, Queued);
        assert!(result.run.worktree.is_none());
        assert_eq!(result.task.status, super::super::tasks::TaskStatus::InProgress);
        assert!(result.queue_reason.as_ref().unwrap().contains("insufficient memory"));
        assert!(fs::read_to_string(&todo_path).unwrap().contains("- [~]"));

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn project_slug_prefers_orchestrator_name() {
        let dir = std::env::temp_dir().join(format!("demerzel-slug-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("orchestrator.json"),
            r#"{"name":"my-slug","type":"app"}"#,
        )
        .unwrap();
        assert_eq!(project_slug(&dir).unwrap(), "my-slug");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_prompt_includes_source_url() {
        let task = Task {
            id: "t1".into(),
            project: "/p".into(),
            title: "Fix".into(),
            status: super::super::tasks::TaskStatus::Todo,
            source: "github".into(),
            url: Some("https://example.test/1".into()),
        };
        assert_eq!(
            task_prompt_text(&task),
            "Fix\n\nSource: https://example.test/1"
        );
    }

    #[test]
    #[cfg(unix)]
    fn start_agent_from_alert_goes_to_review_not_main() {
        use crate::backend::alerts::EventKind;
        use crate::backend::autofix::{
            build_alert_autofix_prompt, start_agent_from_alert, AlertAutofixContext,
            StartAlertAgentParams,
        };

        let _guard = ENV_LOCK.lock().unwrap();
        let pid = std::process::id();
        let repo = std::env::temp_dir().join(format!("demerzel-alert-repo-{pid}"));
        let wt_root = std::env::temp_dir().join(format!("demerzel-alert-wt-{pid}"));
        let fake_dir = std::env::temp_dir().join(format!("demerzel-alert-fake-{pid}"));
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
        let _ = fs::remove_dir_all(&fake_dir);
        init_repo(&repo);
        fs::write(
            repo.join("orchestrator.json"),
            r#"{"name":"alert-app","type":"app","commands":{"test":"exit 0"},"agents":{"autofix":"auto"}}"#,
        )
        .unwrap();
        run_git(&repo, &["add", "orchestrator.json"]).unwrap();
        run_git(&repo, &["commit", "-m", "orchestrator"]).unwrap();
        unsafe { std::env::set_var("DEMERZEL_WORKTREES_DIR", &wt_root) };
        fs::create_dir_all(&fake_dir).unwrap();
        install_fake_claude(
            &fake_dir,
            "#!/bin/sh\nset -e\necho alert-fix\nprintf 'fixed\\n' > fix.txt\ngit add fix.txt\ngit -c user.email=t@t -c user.name=t commit -m fix\nexit 0\n",
        );

        let prompt = build_alert_autofix_prompt(&AlertAutofixContext {
            project_path: repo.display().to_string(),
            project: "alert-app".into(),
            message: "process alert-app exited with code 1".into(),
            kind: EventKind::ProcessExited,
            command: Some("bun run dev".into()),
            log_tail: Some("err| boom".into()),
            diff: None,
            agent_hint: None,
        });
        let mut reg = AgentRunRegistry::new();
        let mut limiter = always_free_limiter();
        let result = start_agent_from_alert(StartAlertAgentParams {
            project_path: &repo,
            prompt: &prompt,
            registry: &mut reg,
            limiter: &mut limiter,
            timeout: Duration::from_secs(5),
            base_ref: Some("main"),
            cancel: None,
            run_id: Some("alert-1".into()),
            runner: AgentRunner::Claude,
            ollama_model: None,
            acp_command: None,
            mode: AutofixMode::Auto,
        })
        .unwrap();

        assert!(!result.queued);
        assert_eq!(result.mode, AutofixMode::Auto);
        assert_eq!(result.run.status, NeedsReview);
        assert!(result.run.task_id.is_none());
        assert!(
            !repo.join("fix.txt").exists(),
            "agent file must not appear on main"
        );
        assert_eq!(
            git_stdout(&repo, &["status", "--porcelain"]),
            "",
            "main worktree must stay clean"
        );

        remove_worktree(&repo, "alert-app", "alert-1").unwrap();
        unsafe { std::env::remove_var("DEMERZEL_WORKTREES_DIR") };
        unsafe { std::env::remove_var("DEMERZEL_CLAUDE_BIN") };
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&wt_root);
        let _ = fs::remove_dir_all(&fake_dir);
    }
}
