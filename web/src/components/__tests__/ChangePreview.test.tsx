// @vitest-environment jsdom

import { render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { ChangePreview } from "../ChangePreview";

const stub = (response: Response) =>
  vi.stubGlobal(
    "fetch",
    vi.fn(async () => response),
  );

const renderPreview = () => render(<ChangePreview progetto="alpha" change="uno" onClose={vi.fn()} />);

afterEach(() => vi.unstubAllGlobals());

describe("ChangePreview", () => {
  it("frames the plan when the server answers HTML", async () => {
    stub(new Response("<p>plan</p>", { headers: { "content-type": "text/html; charset=utf-8" } }));
    renderPreview();

    const frame = await screen.findByTitle("Plan of uno");
    expect(frame.tagName).toBe("IFRAME");
    expect(frame.getAttribute("sandbox")).toBe("allow-scripts");
    expect(frame.getAttribute("src")).toContain("change=uno");
  });

  it("renders markdown and never raw HTML", async () => {
    stub(
      new Response('# titolo\n\n<img src="x" onerror="alert(1)">', {
        headers: { "content-type": "text/markdown; charset=utf-8" },
      }),
    );
    const { container } = renderPreview();

    await screen.findByRole("heading", { name: "titolo" });
    expect(container.querySelector("img")).toBeNull();
  });

  it("reports an unreadable change", async () => {
    stub(new Response("", { status: 404 }));
    renderPreview();

    await screen.findByText("The files of uno could not be read.");
  });
});
