/// <reference types="bun-types" />
import { describe, expect, test } from "bun:test";
import {
  canStopManagedPort,
  detectPortConflict,
  isSystemPort,
  shortProjectLabel,
  clampPortPollInterval,
  portStatusLabel,
  suggestFreePort,
} from "./ports";
import type { PortRow } from "./types";

function row(partial: Partial<PortRow> & Pick<PortRow, "managed_id" | "status">): PortRow {
  return {
    port: 5100,
    project: "api",
    command: "node",
    pid: 42,
    ...partial,
  };
}

describe("portStatusLabel", () => {
  test("maps inventory statuses for the ports table", () => {
    expect(portStatusLabel("ok")).toBe("ok");
    expect(portStatusLabel("conflict")).toBe("конфликт");
    expect(portStatusLabel("foreign")).toBe("чужой");
  });
});

describe("canStopManagedPort", () => {
  test("allows stop only for orchestrator-managed listeners", () => {
    expect(canStopManagedPort(row({ managed_id: 7, status: "ok" }))).toBe(true);
    expect(canStopManagedPort(row({ managed_id: null, status: "foreign" }))).toBe(false);
    expect(canStopManagedPort(row({ managed_id: null, status: "conflict" }))).toBe(false);
  });
});

describe("clampPortPollInterval", () => {
  test("keeps values inside 1..60 seconds", () => {
    expect(clampPortPollInterval(5)).toBe(5);
    expect(clampPortPollInterval(0)).toBe(1);
    expect(clampPortPollInterval(99)).toBe(60);
    expect(clampPortPollInterval(3.9)).toBe(3);
    expect(clampPortPollInterval(Number.NaN)).toBe(5);
  });
});

describe("isSystemPort", () => {
  test("macOS system daemons are system", () => {
    expect(isSystemPort({ command: "rapportd", status: "foreign", managed_id: null })).toBe(true);
  });
  test("IDE helpers are system", () => {
    expect(isSystemPort({ command: "Cursor Helper (Plugin)", status: "foreign", managed_id: null })).toBe(true);
  });
  test("a dev server is not system", () => {
    expect(isSystemPort({ command: "node", status: "foreign", managed_id: null })).toBe(false);
  });
  test("managed or conflicting ports are never system", () => {
    expect(isSystemPort({ command: "rapportd", status: "conflict", managed_id: null })).toBe(false);
    expect(isSystemPort({ command: "rapportd", status: "ok", managed_id: 3 })).toBe(false);
  });
});

describe("shortProjectLabel", () => {
  test("keeps plain names and shortens paths to the last two folders", () => {
    expect(shortProjectLabel("api")).toBe("api");
    expect(shortProjectLabel("/Users/oleg/code/korzhanov/bombanoid/www")).toBe("bombanoid/www");
    expect(shortProjectLabel("/a/b/")).toBe("a/b");
    expect(shortProjectLabel(null)).toBe("—");
  });
});

describe("suggestFreePort", () => {
  test("returns the first free port above the conflicting one", () => {
    expect(suggestFreePort(5100, [5100, 5101])).toBe(5102);
  });

  test("skips ports already in use from the inventory", () => {
    expect(suggestFreePort(5100, new Set([5101, 5102, 5104]))).toBe(5103);
  });

  test("returns null when no free port is within span", () => {
    expect(suggestFreePort(5100, [5101, 5102], 2)).toBeNull();
  });

  test("never suggests a port above 65535", () => {
    expect(suggestFreePort(65535, [])).toBeNull();
  });
});

describe("detectPortConflict", () => {
  test("returns null when no port is in conflict", () => {
    expect(
      detectPortConflict([
        row({ port: 5100, managed_id: 1, status: "ok", project: "/app/a" }),
        row({ port: 5101, managed_id: null, status: "foreign", project: null }),
      ]),
    ).toBeNull();
  });

  test("returns conflict info and suggests next free port skipping used ones", () => {
    const res = detectPortConflict(
      [
        row({ port: 5100, managed_id: null, status: "conflict", command: "vite", project: "/app/a" }),
        row({ port: 5101, managed_id: 2, status: "ok", command: "node", project: "/app/b" }),
      ],
      "/app/a",
    );
    expect(res).toEqual({
      port: 5100,
      message: "Порт 5100 занят (vite)",
      suggestion: 5102,
    });
  });

  test("prefers conflict matching current projectPath over other conflicts", () => {
    const res = detectPortConflict(
      [
        row({ port: 3000, managed_id: null, status: "conflict", command: "next", project: "/app/other" }),
        row({ port: 5173, managed_id: null, status: "conflict", command: "vite", project: "/app/mine" }),
      ],
      "/app/mine",
    );
    expect(res?.port).toBe(5173);
    expect(res?.suggestion).toBe(5174);
  });
});
