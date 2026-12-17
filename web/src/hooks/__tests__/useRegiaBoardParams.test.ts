// @vitest-environment jsdom

import { createElement, type ReactNode } from "react";
import { act, renderHook } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { MemoryRouter, useLocation } from "react-router-dom";

import {
  parseRegiaBoardParams,
  useRegiaBoardParams,
  writeRegiaBoardParams,
  type RegiaBoardParams,
} from "../useRegiaBoardParams";

describe("parseRegiaBoardParams", () => {
  it("uses the defaults on an empty URL", () => {
    expect(parseRegiaBoardParams(new URLSearchParams(""))).toEqual({ tab: "board", progetto: "", arch: null });
  });

  it("reads every valid value", () => {
    expect(parseRegiaBoardParams(new URLSearchParams("tab=archive&progetto=second-brain&arch=settimana"))).toEqual({
      tab: "archive",
      progetto: "second-brain",
      arch: "settimana",
    });
  });

  it("keeps the full archive list reachable", () => {
    expect(parseRegiaBoardParams(new URLSearchParams("arch=tutto")).arch).toBe("tutto");
  });

  it("ignores invalid values and keeps the rest", () => {
    expect(parseRegiaBoardParams(new URLSearchParams("tab=nope&progetto=alpha&arch=ieri"))).toEqual({
      tab: "board",
      progetto: "alpha",
      arch: null,
    });
  });
});

describe("writeRegiaBoardParams", () => {
  it("round-trips a parsed URL", () => {
    const parsed = parseRegiaBoardParams(new URLSearchParams("tab=queue&progetto=alpha+beta&arch=mese"));
    expect(writeRegiaBoardParams(new URLSearchParams(""), parsed).toString()).toBe(
      "tab=queue&progetto=alpha+beta&arch=mese",
    );
  });

  it("drops the defaults instead of writing them", () => {
    const defaults: RegiaBoardParams = { tab: "board", progetto: "", arch: null };
    expect(writeRegiaBoardParams(new URLSearchParams("tab=queue&progetto=alpha&arch=oggi"), defaults).toString()).toBe(
      "",
    );
  });

  it("leaves unrelated parameters untouched", () => {
    const next = writeRegiaBoardParams(new URLSearchParams("session=s1&tab=queue"), {
      tab: "knowledge",
      progetto: "alpha",
      arch: null,
    });
    expect(next.get("session")).toBe("s1");
    expect(next.get("tab")).toBe("knowledge");
    expect(next.get("progetto")).toBe("alpha");
    expect(next.get("arch")).toBeNull();
  });
});

describe("useRegiaBoardParams", () => {
  const wrapper =
    (initialEntry: string) =>
    ({ children }: { children: ReactNode }) =>
      createElement(MemoryRouter, { initialEntries: [initialEntry] }, children);

  const render = (initialEntry: string) =>
    renderHook(
      () => ({ controls: useRegiaBoardParams(), location: useLocation() }),
      { wrapper: wrapper(initialEntry) },
    );

  it("starts from the URL", () => {
    const { result } = render("/board?tab=archive&progetto=alpha&arch=oggi");
    expect(result.current.controls.params).toEqual({
      tab: "archive",
      progetto: "alpha",
      arch: "oggi",
    });
  });

  it("writes one field at a time and preserves the others", () => {
    const { result } = render("/board?tab=archive&progetto=alpha&session=s1");
    act(() => result.current.controls.setTab("queue"));
    expect(result.current.controls.params.tab).toBe("queue");
    expect(result.current.controls.params.progetto).toBe("alpha");
    expect(result.current.location.search).toContain("session=s1");
    act(() => result.current.controls.setArch("mese"));
    expect(result.current.controls.params.arch).toBe("mese");
    act(() => result.current.controls.setProgetto(""));
    expect(result.current.controls.params.progetto).toBe("");
  });
});
