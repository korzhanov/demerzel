//! Конфиг проекта `orchestrator.json` (#5).
//!
//! Лежит в корне каждого проекта и подпроекта. Валидация выполняется при загрузке,
//! ошибка содержит путь к файлу и причину.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use super::ports::PortRange;

pub const CONFIG_FILE: &str = "orchestrator.json";
const PACKAGE_JSON: &str = "package.json";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProjectType {
    App,
    Parser,
    Dashboard,
    Service,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Commands {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migrate: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PortsConfig {
    pub range: [u16; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TasksConfig {
    pub source: String,
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    /// Notion database id (`source: "notion"`, #36).
    #[serde(default)]
    pub database_id: Option<String>,
    /// Notion title property name (default `Name`).
    #[serde(default)]
    pub title_property: Option<String>,
    /// Notion status property name (default `Status`).
    #[serde(default)]
    pub status_property: Option<String>,
}

fn default_pulse_interval_secs() -> u64 {
    30
}

fn default_pulse_timeout_secs() -> u64 {
    5
}

/// Источник пульса проекта: команда (stdout JSON) **или** файл (#97).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PulseConfig {
    /// Shell-команда; stdout = JSON пульса. Взаимоисключает с `file`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Путь к JSON относительно корня проекта. Взаимоисключает с `command`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Интервал опроса, секунды (по умолчанию 30).
    #[serde(default = "default_pulse_interval_secs")]
    pub interval_secs: u64,
    /// Таймаут команды, секунды (по умолчанию 5). Для `file` игнорируется.
    #[serde(default = "default_pulse_timeout_secs")]
    pub timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectConfig {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: ProjectType,
    #[serde(default)]
    pub commands: Commands,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ports: Option<PortsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks: Option<TasksConfig>,
    /// Опрос прогресса проекта (#97); снимок попадает в summary / виджет (#98).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pulse: Option<PulseConfig>,
    /// Раннер агента на проект (#95); перекрывает `settings.agents.runner`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<ProjectAgentsConfig>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Выбранные пользователем автозадачи (#153).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation: Option<AutomationConfig>,
}

/// Секция `automation` в `orchestrator.json` (#153): что запускать из обнаруженных.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct AutomationConfig {
    #[serde(default)]
    pub selected: Vec<AutomationSelection>,
    /// Internal app schedule (minutes; zero/disabled means manual only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedules: Vec<AutomationSchedule>,
    /// Правило перезапуска упавшей автозадачи (#153, этап D). По умолчанию выключено.
    #[serde(default)]
    pub restart: RestartRule,
    /// Подсказка агенту (текст или путь к файлу относительно проекта, напр. `AGENTS.md`) (#153).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AutomationSchedule {
    pub source: String,
    pub name: String,
    #[serde(default)]
    pub interval_minutes: u32,
    #[serde(default)]
    pub enabled: bool,
}

/// Перезапуск после сбоя: выключен по умолчанию, `max_retries` — сколько раз подряд пробовать.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RestartRule {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
}

fn default_max_retries() -> u32 {
    3
}

impl Default for RestartRule {
    fn default() -> Self {
        Self { enabled: false, max_retries: default_max_retries() }
    }
}

/// Одна выбранная пользователем задача: источник и имя (скрипт, цель, ключ).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AutomationSelection {
    pub source: String,
    pub name: String,
}

/// Секция `agents` в `orchestrator.json` (#95 / #96).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ProjectAgentsConfig {
    /// Идентификатор раннера (`claude`, `ollama`, `codex`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
    /// Автофикс по алерту (#96): `off` / `suggest` / `auto`; перекрывает settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autofix: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    Parse(String),
    EmptyName,
    InvalidPortRange { start: u16, end: u16 },
    DefaultOutsideRange { port: u16 },
    UnknownTaskSource(String),
    PulseMissingSource,
    PulseBothSources,
    PulseEmptyCommand,
    PulseEmptyFile,
    PulseIntervalZero,
    PulseTimeoutZero,
    UnknownAgentRunner(String),
    UnknownAutofixMode(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Parse(e) => write!(f, "invalid JSON: {e}"),
            ConfigError::EmptyName => write!(f, "name must not be empty"),
            ConfigError::InvalidPortRange { start, end } => {
                write!(f, "port range {start}..{end} is inverted")
            }
            ConfigError::DefaultOutsideRange { port } => {
                write!(f, "default port {port} is outside the range")
            }
            ConfigError::UnknownTaskSource(s) => write!(f, "unknown task source '{s}'"),
            ConfigError::PulseMissingSource => {
                write!(f, "pulse requires exactly one of command or file")
            }
            ConfigError::PulseBothSources => {
                write!(f, "pulse cannot set both command and file")
            }
            ConfigError::PulseEmptyCommand => write!(f, "pulse.command must not be empty"),
            ConfigError::PulseEmptyFile => write!(f, "pulse.file must not be empty"),
            ConfigError::PulseIntervalZero => write!(f, "pulse.interval_secs must be ≥ 1"),
            ConfigError::PulseTimeoutZero => write!(f, "pulse.timeout_secs must be ≥ 1"),
            ConfigError::UnknownAgentRunner(s) => write!(f, "unknown agents.runner '{s}'"),
            ConfigError::UnknownAutofixMode(s) => write!(f, "unknown agents.autofix '{s}'"),
        }
    }
}

const TASK_SOURCES: &[&str] = &["todo", "tasks-json", "github", "notion"];

/// Разбирает и валидирует конфиг. Путь к файлу добавляется вызывающим кодом.
pub fn parse(json: &str) -> Result<ProjectConfig, ConfigError> {
    let cfg: ProjectConfig =
        serde_json::from_str(json).map_err(|e| ConfigError::Parse(e.to_string()))?;
    validate(&cfg)?;
    Ok(cfg)
}

/// Читает `orchestrator.json` из папки проекта, если файл есть и валиден.
pub fn load_from_dir(dir: &Path) -> Option<ProjectConfig> {
    let path = dir.join(CONFIG_FILE);
    let raw = fs::read_to_string(path).ok()?;
    parse(&raw).ok()
}

/// Missing configuration is allowed; malformed or unreadable configuration is not.
pub fn load_checked(dir: &Path) -> Result<Option<ProjectConfig>, String> {
    let path = dir.join(CONFIG_FILE);
    match fs::read_to_string(&path) {
        Ok(text) => parse(&text)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Сообщение `dem sync`, когда `commands.migrate` нет или пусто (#43).
pub const MIGRATE_SKIPPED: &str = "no commands.migrate; skipped";

/// ORM-агностичная команда миграций из `orchestrator.json` (#43).
///
/// Пустая строка и пробелы считаются отсутствием поля — `dem sync` пропускает миграции.
pub fn resolve_migrate_command(commands: &Commands) -> Option<&str> {
    commands
        .migrate
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Команда тестов проекта из `orchestrator.json` (#31).
///
/// Пустая строка / пробелы → `None` (прогон после агента пропускается).
pub fn resolve_test_command(commands: &Commands) -> Option<&str> {
    commands
        .test
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Команда запуска для UI / менеджера процессов.
///
/// Порядок:
/// 1. `commands.dev` из `orchestrator.json`
/// 2. если в `package.json` есть `scripts.dev` — `bun|pnpm|npm run dev` по lockfile
///
/// Если ни того ни другого нет (как у корня 100words только с `pipeline`) — `None`:
/// UI должен спросить команду у пользователя.
pub fn resolve_dev_command(dir: &Path) -> Option<String> {
    if let Some(cfg) = load_from_dir(dir)
        && let Some(dev) = cfg.commands.dev.filter(|s| !s.trim().is_empty()) {
            return Some(dev);
        }
    package_json_dev_command(dir)
}

fn package_json_dev_command(dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(dir.join(PACKAGE_JSON)).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let has_dev = value
        .get("scripts")
        .and_then(|s| s.get("dev"))
        .and_then(|d| d.as_str())
        .is_some_and(|s| !s.is_empty());
    if !has_dev {
        return None;
    }
    let runner = if dir.join("bun.lock").exists() || dir.join("bun.lockb").exists() {
        "bun"
    } else if dir.join("pnpm-lock.yaml").exists() {
        "pnpm"
    } else if dir.join("yarn.lock").exists() {
        "yarn"
    } else {
        "npm"
    };
    Some(format!("{runner} run dev"))
}

pub fn validate(cfg: &ProjectConfig) -> Result<(), ConfigError> {
    if cfg.name.trim().is_empty() {
        return Err(ConfigError::EmptyName);
    }
    if let Some(ports) = &cfg.ports {
        let range = PortRange::new(ports.range[0], ports.range[1]).ok_or(
            ConfigError::InvalidPortRange { start: ports.range[0], end: ports.range[1] },
        )?;
        if let Some(d) = ports.default
            && !range.contains(d) {
                return Err(ConfigError::DefaultOutsideRange { port: d });
            }
    }
    if let Some(tasks) = &cfg.tasks
        && !TASK_SOURCES.contains(&tasks.source.as_str()) {
            return Err(ConfigError::UnknownTaskSource(tasks.source.clone()));
        }
    if let Some(pulse) = &cfg.pulse {
        validate_pulse(pulse)?;
    }
    if let Some(agents) = &cfg.agents {
        validate_project_agents(agents)?;
    }
    Ok(())
}

/// Известные значения `agents.runner` в `orchestrator.json` (#95).
const AGENT_RUNNERS: &[&str] = &[
    "claude",
    "codex",
    "gemini",
    "aider",
    "opencode",
    "cursor_agent",
    "cursor-agent",
    "agent",
    "hermes",
    "grok",
    "ollama",
];

pub fn validate_project_agents(agents: &ProjectAgentsConfig) -> Result<(), ConfigError> {
    if let Some(raw) = agents.runner.as_deref() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ConfigError::UnknownAgentRunner(raw.to_string()));
        }
        let key = trimmed.to_ascii_lowercase();
        if !AGENT_RUNNERS.contains(&key.as_str()) {
            return Err(ConfigError::UnknownAgentRunner(raw.to_string()));
        }
    }
    if let Some(raw) = agents.autofix.as_deref() {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || super::agents::AutofixMode::parse(trimmed).is_err()
        {
            return Err(ConfigError::UnknownAutofixMode(raw.to_string()));
        }
    }
    Ok(())
}

/// Непустой `agents.runner` из конфига проекта (#95).
pub fn resolve_project_agent_runner(cfg: &ProjectConfig) -> Option<&str> {
    cfg.agents
        .as_ref()
        .and_then(|a| a.runner.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Валидирует `pulse` в `orchestrator.json` (#97).
pub fn validate_pulse(pulse: &PulseConfig) -> Result<(), ConfigError> {
    let cmd_raw = pulse.command.as_deref();
    let file_raw = pulse.file.as_deref();
    let cmd = cmd_raw.map(str::trim).filter(|s| !s.is_empty());
    let file = file_raw.map(str::trim).filter(|s| !s.is_empty());

    match (cmd_raw, file_raw, cmd, file) {
        (_, _, Some(_), Some(_)) => return Err(ConfigError::PulseBothSources),
        (Some(s), None, None, None) if s.trim().is_empty() => {
            return Err(ConfigError::PulseEmptyCommand);
        }
        (None, Some(s), None, None) if s.trim().is_empty() => {
            return Err(ConfigError::PulseEmptyFile);
        }
        (_, _, None, None) => return Err(ConfigError::PulseMissingSource),
        (_, _, Some(_), None) | (_, _, None, Some(_)) => {}
    }

    if pulse.interval_secs == 0 {
        return Err(ConfigError::PulseIntervalZero);
    }
    if pulse.timeout_secs == 0 {
        return Err(ConfigError::PulseTimeoutZero);
    }
    Ok(())
}

/// Непустая команда пульса, если источник — `command`.
pub fn resolve_pulse_command(pulse: &PulseConfig) -> Option<&str> {
    pulse
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Непустой путь файла пульса, если источник — `file`.
pub fn resolve_pulse_file(pulse: &PulseConfig) -> Option<&str> {
    pulse
        .file
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"{
        "name": "api",
        "type": "service",
        "commands": { "dev": "npm run dev", "migrate": "npx prisma migrate deploy" },
        "ports": { "range": [5100, 5199], "default": 5100 },
        "tasks": { "source": "github" },
        "env": { "LOG_LEVEL": "debug" }
    }"#;

    #[test]
    fn parses_valid_config() {
        let cfg = parse(VALID).unwrap();
        assert_eq!(cfg.name, "api");
        assert_eq!(cfg.kind, ProjectType::Service);
        assert_eq!(cfg.commands.migrate.as_deref(), Some("npx prisma migrate deploy"));
    }

    #[test]
    fn minimal_config_is_enough() {
        let cfg = parse(r#"{ "name": "parser", "type": "parser" }"#).unwrap();
        assert!(cfg.ports.is_none());
        assert!(cfg.commands.dev.is_none());
        assert!(resolve_migrate_command(&cfg.commands).is_none());
    }

    #[test]
    fn resolve_migrate_reads_nonempty_command() {
        let cfg = parse(VALID).unwrap();
        assert_eq!(
            resolve_migrate_command(&cfg.commands),
            Some("npx prisma migrate deploy")
        );
    }

    #[test]
    fn resolve_migrate_skips_blank_and_missing() {
        let blank = parse(
            r#"{ "name": "api", "type": "service", "commands": { "migrate": "  " } }"#,
        )
        .unwrap();
        assert!(resolve_migrate_command(&blank.commands).is_none());
        assert_eq!(MIGRATE_SKIPPED, "no commands.migrate; skipped");

        let missing = parse(r#"{ "name": "api", "type": "service" }"#).unwrap();
        assert!(resolve_migrate_command(&missing.commands).is_none());
    }

    #[test]
    fn resolve_test_reads_nonempty_and_skips_blank() {
        let with = parse(
            r#"{ "name": "api", "type": "service", "commands": { "test": "bun test" } }"#,
        )
        .unwrap();
        assert_eq!(resolve_test_command(&with.commands), Some("bun test"));

        let blank = parse(
            r#"{ "name": "api", "type": "service", "commands": { "test": "   " } }"#,
        )
        .unwrap();
        assert!(resolve_test_command(&blank.commands).is_none());
        assert!(resolve_test_command(&Commands::default()).is_none());
    }

    #[test]
    fn rejects_inverted_range() {
        let json = r#"{ "name": "a", "type": "app", "ports": { "range": [5200, 5100] } }"#;
        assert!(matches!(parse(json), Err(ConfigError::InvalidPortRange { .. })));
    }

    #[test]
    fn rejects_default_outside_range() {
        let json = r#"{ "name": "a", "type": "app", "ports": { "range": [5100, 5110], "default": 5200 } }"#;
        assert!(matches!(parse(json), Err(ConfigError::DefaultOutsideRange { port: 5200 })));
    }

    #[test]
    fn rejects_unknown_task_source() {
        let json = r#"{ "name": "a", "type": "app", "tasks": { "source": "jira" } }"#;
        assert!(matches!(parse(json), Err(ConfigError::UnknownTaskSource(_))));
    }

    #[test]
    fn parses_project_agents_runner() {
        let json = r#"{
            "name": "a",
            "type": "app",
            "agents": { "runner": "ollama" }
        }"#;
        let cfg = parse(json).unwrap();
        assert_eq!(resolve_project_agent_runner(&cfg), Some("ollama"));
    }

    #[test]
    fn parses_project_agents_autofix() {
        let json = r#"{
            "name": "a",
            "type": "app",
            "agents": { "runner": "claude", "autofix": "suggest" }
        }"#;
        let cfg = parse(json).unwrap();
        assert_eq!(
            cfg.agents.as_ref().and_then(|a| a.autofix.as_deref()),
            Some("suggest")
        );
    }

    #[test]
    fn rejects_unknown_agents_autofix() {
        let json = r#"{ "name": "a", "type": "app", "agents": { "autofix": "maybe" } }"#;
        assert!(matches!(
            parse(json),
            Err(ConfigError::UnknownAutofixMode(_))
        ));
    }

    #[test]
    fn rejects_unknown_agents_runner() {
        let json = r#"{ "name": "a", "type": "app", "agents": { "runner": "chatgpt" } }"#;
        assert!(matches!(
            parse(json),
            Err(ConfigError::UnknownAgentRunner(_))
        ));
    }

    #[test]
    fn parses_github_task_source_with_repository_and_label() {
        let json = r#"{
            "name": "a",
            "type": "app",
            "tasks": { "source": "github", "repository": "owner/name", "label": "phase-3" }
        }"#;
        let cfg = parse(json).unwrap();
        let tasks = cfg.tasks.unwrap();
        assert_eq!(tasks.source, "github");
        assert_eq!(tasks.repository.as_deref(), Some("owner/name"));
        assert_eq!(tasks.label.as_deref(), Some("phase-3"));
    }

    #[test]
    fn parses_notion_task_source_with_database_and_properties() {
        let json = r#"{
            "name": "a",
            "type": "app",
            "tasks": {
                "source": "notion",
                "database_id": "01234567-89ab-cdef-0123-456789abcdef",
                "title_property": "Задача",
                "status_property": "Статус"
            }
        }"#;
        let cfg = parse(json).unwrap();
        let tasks = cfg.tasks.unwrap();
        assert_eq!(tasks.source, "notion");
        assert_eq!(
            tasks.database_id.as_deref(),
            Some("01234567-89ab-cdef-0123-456789abcdef")
        );
        assert_eq!(tasks.title_property.as_deref(), Some("Задача"));
        assert_eq!(tasks.status_property.as_deref(), Some("Статус"));
    }

    #[test]
    fn rejects_unknown_project_type() {
        let json = r#"{ "name": "a", "type": "game" }"#;
        assert!(matches!(parse(json), Err(ConfigError::Parse(_))));
    }

    #[test]
    fn rejects_empty_name() {
        assert_eq!(parse(r#"{ "name": " ", "type": "app" }"#), Err(ConfigError::EmptyName));
    }

    #[test]
    fn parses_pulse_command() {
        let cfg = parse(
            r#"{
                "name": "parser",
                "type": "parser",
                "pulse": {
                    "command": "bun run pulse",
                    "interval_secs": 15,
                    "timeout_secs": 3
                }
            }"#,
        )
        .unwrap();
        let pulse = cfg.pulse.unwrap();
        assert_eq!(resolve_pulse_command(&pulse), Some("bun run pulse"));
        assert!(resolve_pulse_file(&pulse).is_none());
        assert_eq!(pulse.interval_secs, 15);
        assert_eq!(pulse.timeout_secs, 3);
    }

    #[test]
    fn parses_pulse_file_with_defaults() {
        let cfg = parse(
            r#"{ "name": "parser", "type": "parser", "pulse": { "file": "pulse.json" } }"#,
        )
        .unwrap();
        let pulse = cfg.pulse.unwrap();
        assert_eq!(resolve_pulse_file(&pulse), Some("pulse.json"));
        assert_eq!(pulse.interval_secs, 30);
        assert_eq!(pulse.timeout_secs, 5);
    }

    #[test]
    fn rejects_pulse_both_sources() {
        let json = r#"{
            "name": "p",
            "type": "parser",
            "pulse": { "command": "echo hi", "file": "pulse.json" }
        }"#;
        assert_eq!(parse(json), Err(ConfigError::PulseBothSources));
    }

    #[test]
    fn rejects_pulse_missing_and_blank() {
        assert_eq!(
            parse(r#"{ "name": "p", "type": "parser", "pulse": {} }"#),
            Err(ConfigError::PulseMissingSource)
        );
        assert_eq!(
            parse(r#"{ "name": "p", "type": "parser", "pulse": { "command": "  " } }"#),
            Err(ConfigError::PulseEmptyCommand)
        );
        assert_eq!(
            parse(r#"{ "name": "p", "type": "parser", "pulse": { "file": "" } }"#),
            Err(ConfigError::PulseEmptyFile)
        );
    }

    #[test]
    fn rejects_pulse_zero_interval_or_timeout() {
        assert_eq!(
            parse(
                r#"{ "name": "p", "type": "parser", "pulse": { "file": "a.json", "interval_secs": 0 } }"#
            ),
            Err(ConfigError::PulseIntervalZero)
        );
        assert_eq!(
            parse(
                r#"{ "name": "p", "type": "parser", "pulse": { "command": "true", "timeout_secs": 0 } }"#
            ),
            Err(ConfigError::PulseTimeoutZero)
        );
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("demerzel-cfg-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn resolve_prefers_orchestrator_dev() {
        let dir = tmp("orch");
        fs::write(
            dir.join(CONFIG_FILE),
            r#"{ "name": "root", "type": "app", "commands": { "dev": "bun run pipeline" } }"#,
        )
        .unwrap();
        fs::write(
            dir.join(PACKAGE_JSON),
            r#"{ "scripts": { "dev": "vite", "pipeline": "echo hi" } }"#,
        )
        .unwrap();
        assert_eq!(resolve_dev_command(&dir).as_deref(), Some("bun run pipeline"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_falls_back_to_package_scripts_dev() {
        let dir = tmp("pkg");
        fs::write(dir.join(PACKAGE_JSON), r#"{ "scripts": { "dev": "vite dev" } }"#).unwrap();
        fs::write(dir.join("bun.lock"), "").unwrap();
        assert_eq!(resolve_dev_command(&dir).as_deref(), Some("bun run dev"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_none_without_dev_script() {
        let dir = tmp("nodev");
        fs::write(
            dir.join(PACKAGE_JSON),
            r#"{ "scripts": { "pipeline": "bun server.ts" } }"#,
        )
        .unwrap();
        assert_eq!(resolve_dev_command(&dir), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_checked_missing_is_none() {
        let dir = tmp("nocheck");
        assert_eq!(load_checked(&dir).unwrap(), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_checked_rejects_bad_json() {
        let dir = tmp("badcheck");
        fs::write(dir.join(CONFIG_FILE), "{").unwrap();
        assert!(load_checked(&dir).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
