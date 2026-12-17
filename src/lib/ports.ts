import type { PortRow } from "./types";

export type PortStatus = PortRow["status"];

/** Подписи статусов инвентаря портов для таблицы UI. */
export function portStatusLabel(status: PortStatus): string {
  switch (status) {
    case "ok":
      return "ok";
    case "conflict":
      return "конфликт";
    case "foreign":
      return "чужой";
    default: {
      const _exhaustive: never = status;
      return _exhaustive;
    }
  }
}

/** Остановить можно только процесс, который запустил оркестратор. */
export function canStopManagedPort(row: Pick<PortRow, "managed_id">): boolean {
  return row.managed_id !== null;
}

/** Интервал опроса портов, секунды (1–60). */
export function clampPortPollInterval(raw: number): number {
  if (!Number.isFinite(raw)) return 5;
  return Math.max(1, Math.min(60, Math.trunc(raw)));
}

/** Системные процессы macOS и служебные хелперы IDE — не чужие серверы (#122). */
const SYSTEM_PROCESS_NAMES = new Set([
  "rapportd",
  "ControlCenter",
  "Cloud",
  "AMPDevicesAgent",
  "sharingd",
  "controlcenter",
  "launchd",
  "mDNSResponder",
  "remoted",
]);

export function isSystemPort(row: Pick<PortRow, "command" | "status" | "managed_id">): boolean {
  if (row.managed_id !== null || row.status === "conflict") return false;
  if (SYSTEM_PROCESS_NAMES.has(row.command)) return true;
  return /\bHelper\b/.test(row.command);
}

/**
 * Имя проекта для таблицы портов. Для распознанных по папке проектов бэкенд отдаёт полный путь;
 * показываем последние две папки (`bombanoid/www`), полный путь остаётся в подсказке.
 */
export function shortProjectLabel(project: string | null): string {
  if (!project) return "—";
  if (!project.includes("/")) return project;
  const parts = project.split("/").filter(Boolean);
  return parts.slice(-2).join("/");
}

/**
 * Свободный порт для предложения при конфликте (#191).
 * Идёт вверх от `preferred`, пропуская занятые; null, если в пределах `span` нет свободного.
 */
export function suggestFreePort(
  preferred: number,
  usedPorts: Iterable<number>,
  span = 50,
): number | null {
  const used = new Set(usedPorts);
  for (let port = preferred + 1; port <= Math.min(65535, preferred + span); port++) {
    if (!used.has(port)) return port;
  }
  return null;
}

export interface PortConflictInfo {
  port: number;
  message: string;
  suggestion: number | null;
}

/**
 * Находит конфликт портов в инвентаре (с приоритетом текущего проекта) и подбирает свободный порт (#191).
 */
export function detectPortConflict(
  rows: readonly PortRow[],
  projectPath?: string,
): PortConflictInfo | null {
  const conflicts = rows.filter((r) => r.status === "conflict");
  if (conflicts.length === 0) return null;
  const hit =
    (projectPath ? conflicts.find((r) => r.project === projectPath) : undefined) ?? conflicts[0];
  return {
    port: hit.port,
    message: `Порт ${hit.port} занят (${hit.command})`,
    suggestion: suggestFreePort(
      hit.port,
      rows.map((r) => r.port),
    ),
  };
}
