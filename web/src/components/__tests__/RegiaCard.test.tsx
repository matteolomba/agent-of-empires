// @vitest-environment jsdom

import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { BoardCard } from "../RegiaCard";
import type { RegiaCard as RegiaCardData } from "../../lib/regiaBoard";

const card: RegiaCardData = {
  change: "uno",
  progetto: "alpha",
  stato: "in corso",
  fetta: "1.1",
  sessioni: [],
  stato_sessioni: [],
  bloccata: false,
  mappa: "non avviato",
};

function renderCard(overrides: Partial<RegiaCardData> = {}, azioneInCorso?: string, onOpen?: () => void) {
  const onAzione = vi.fn();
  render(
    <BoardCard
      card={{ ...card, ...overrides }}
      dragging={false}
      locked={false}
      busy={false}
      onDragStart={vi.fn()}
      onDragEnd={vi.fn()}
      onReset={vi.fn()}
      onAzione={onAzione}
      onOpen={onOpen}
      azioneInCorso={azioneInCorso}
      modelli={[]}
    />,
  );
  return { onAzione };
}

describe("BoardCard", () => {
  it("links the change name to its plan when the server exposes the path", () => {
    renderCard({ path: "/progetti/alpha/openspec/changes/uno" });

    const link = screen.getByRole("link", { name: "uno" });
    expect(link.getAttribute("href")).toBe("/api/regia/change-file?progetto=alpha&change=uno&file=plan.html");
    expect(link.getAttribute("title")).toBe("/progetti/alpha/openspec/changes/uno");
  });

  it("keeps the name as plain text without a path", () => {
    renderCard();

    expect(screen.queryByRole("link")).toBeNull();
    expect(screen.getByText("uno")).toBeTruthy();
  });

  it("opens the preview instead of navigating when the board wires it", () => {
    const onOpen = vi.fn();
    renderCard({ path: "/p" }, undefined, onOpen);

    const notCancelled = fireEvent.click(screen.getByRole("link", { name: "uno" }));
    expect(notCancelled).toBe(false);
    expect(onOpen).toHaveBeenCalledTimes(1);
  });

  it("dispatches the second agent with the model picked in the popover", () => {
    const { onAzione } = renderCard();

    fireEvent.click(screen.getByRole("button", { name: /Secondo agente/ }));
    fireEvent.click(screen.getByRole("menuitemradio", { name: "Default model" }));

    expect(onAzione).toHaveBeenCalledWith("implementa", "");
  });

  it("accepts a custom model id", () => {
    const { onAzione } = renderCard();

    fireEvent.click(screen.getByRole("button", { name: /Secondo agente/ }));
    fireEvent.change(screen.getByLabelText("Custom model id"), { target: { value: "m9" } });
    fireEvent.click(screen.getByRole("button", { name: "Use custom model" }));

    expect(onAzione).toHaveBeenCalledWith("implementa", "m9");
  });

  it("closes the model dialog with Escape and returns focus to its trigger", () => {
    renderCard();

    const trigger = screen.getByRole("button", { name: /Secondo agente/ });
    fireEvent.click(trigger);
    expect(screen.getByRole("dialog", { name: "Model for the second agent" })).toBeTruthy();

    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(trigger);
  });

  it("keeps the outcome region mounted for announcements", () => {
    renderCard();
    expect(screen.getByRole("status").textContent).toBe("");
  });

  it("is reachable by keyboard", () => {
    renderCard({ path: "/p" });

    const link = screen.getByRole("link", { name: "uno" });
    link.focus();
    expect(document.activeElement).toBe(link);
  });

  it("shows the state, the slice and the blocked marker", () => {
    renderCard({ bloccata: true });

    expect(screen.getByText("in corso")).toBeTruthy();
    expect(screen.getByText("slice 1.1")).toBeTruthy();
    expect(screen.getByText("blocked")).toBeTruthy();
  });

  it("queues an action and disables every action while one runs", () => {
    const { onAzione } = renderCard({}, "miglioramenti");

    const action = screen.getByRole("button", { name: "Miglioramenti" });
    expect(action).toHaveProperty("disabled", true);
    fireEvent.click(action);
    expect(onAzione).not.toHaveBeenCalled();
  });
});
