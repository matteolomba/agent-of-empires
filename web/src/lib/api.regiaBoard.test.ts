import { afterEach, describe, expect, it, vi } from "vitest";

import { fetchRegiaBoard, fetchRegiaProjects, moveRegiaCard, undoRegiaMove } from "./api";

afterEach(() => vi.unstubAllGlobals());

describe("regia board API", () => {
  it("sends the documented requests", async () => {
    const fetchMock = vi.fn(async () => new Response(JSON.stringify({})));
    vi.stubGlobal("fetch", fetchMock);

    await fetchRegiaBoard();
    await fetchRegiaBoard("alpha beta");
    await fetchRegiaProjects();
    await moveRegiaCard("one", "fatto");
    await moveRegiaCard("one", "", "alpha");
    await undoRegiaMove();

    const calls = fetchMock.mock.calls.map(([url, init]) => [
      url,
      (init as RequestInit | undefined)?.method ?? "GET",
      (init as RequestInit | undefined)?.body,
    ]);
    expect(calls).toEqual([
      ["/api/board", "GET", undefined],
      ["/api/board?progetto=alpha+beta", "GET", undefined],
      ["/api/progetti", "GET", undefined],
      ["/api/regia/board/move", "POST", JSON.stringify({ change: "one", colonna: "fatto" })],
      ["/api/regia/board/move", "POST", JSON.stringify({ change: "one", colonna: "", progetto: "alpha" })],
      ["/api/regia/board/undo", "POST", JSON.stringify({})],
    ]);
  });

  it("returns null when the server fails", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response("nope", { status: 500 })),
    );
    await expect(fetchRegiaBoard()).resolves.toBeNull();
    await expect(fetchRegiaProjects()).resolves.toBeNull();
    await expect(moveRegiaCard("one", "fatto")).resolves.toBeNull();
    await expect(undoRegiaMove()).resolves.toBeNull();
  });
});
