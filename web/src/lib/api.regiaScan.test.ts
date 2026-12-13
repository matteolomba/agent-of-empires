import { afterEach, describe, expect, it, vi } from "vitest";

import { fetchRegiaScan } from "./api";

afterEach(() => vi.unstubAllGlobals());

describe("regia scan API", () => {
  it("sends the documented requests", async () => {
    const fetchMock = vi.fn(async () => new Response(JSON.stringify({ segnalazioni: [] })));
    vi.stubGlobal("fetch", fetchMock);

    await fetchRegiaScan();
    await fetchRegiaScan(["/home/a b", "/home/c"]);

    const calls = fetchMock.mock.calls.map(([url]) => url);
    expect(calls).toEqual([
      "/api/regia/scan",
      "/api/regia/scan?root=%2Fhome%2Fa+b&root=%2Fhome%2Fc",
    ]);
  });

  it("returns null when the server fails", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => new Response("nope", { status: 500 })),
    );
    await expect(fetchRegiaScan()).resolves.toBeNull();
  });
});
