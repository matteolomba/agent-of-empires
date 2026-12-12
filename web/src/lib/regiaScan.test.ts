import { describe, expect, it } from "vitest";

import { REGIA_TIPO_PROBLEMA_TITOLI, tipoProblemaTitolo } from "./regiaBoard";

describe("regia scan formatting", () => {
  it("labels the known problem types", () => {
    expect(tipoProblemaTitolo("segreto_sospetto")).toBe(REGIA_TIPO_PROBLEMA_TITOLI.segreto_sospetto);
  });

  it("falls back to the server token for an unknown type", () => {
    expect(tipoProblemaTitolo("altro")).toBe("altro");
  });
});
