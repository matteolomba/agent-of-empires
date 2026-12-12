import { afterEach, describe, expect, it, vi } from "vitest";

import { fetchRegiaApprovazioni, inviaRegiaAzione } from "./api";

afterEach(() => vi.unstubAllGlobals());

describe("regia action API", () => {
  it("sends the documented requests", async () => {
    const fetchMock = vi.fn(async () => new Response(JSON.stringify({})));
    vi.stubGlobal("fetch", fetchMock);

    await fetchRegiaApprovazioni();
    await inviaRegiaAzione({ azione: "miglioramenti", change: "uno" });
    await inviaRegiaAzione({ azione: "implementa", change: "due", modello: "opus" });

    const calls = fetchMock.mock.calls.map(([url, init]) => [
      url,
      (init as RequestInit | undefined)?.method ?? "GET",
      (init as RequestInit | undefined)?.body,
    ]);
    expect(calls).toEqual([
      ["/api/regia/approvazioni", "GET", undefined],
      ["/api/regia/azioni", "POST", JSON.stringify({ azione: "miglioramenti", change: "uno" })],
      ["/api/regia/azioni", "POST", JSON.stringify({ azione: "implementa", change: "due", modello: "opus" })],
    ]);
  });

  it("returns null when the server fails", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response("nope", { status: 500 })),
    );
    await expect(fetchRegiaApprovazioni()).resolves.toBeNull();
    await expect(inviaRegiaAzione({ azione: "bug", change: "uno" })).resolves.toBeNull();
  });
});
