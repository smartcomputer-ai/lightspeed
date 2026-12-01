// @vitest-environment jsdom
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { BlobTooLarge } from "@/lib/blob-preview";
import { renderToString } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { ExpandableContent } from "./expandable-content";

describe("ExpandableContent", () => {
  it("renders the bounded preview, marker, and CAS expansion action", () => {
    const html = renderToString(createElement(ExpandableContent, {
      text: "bounded preview",
      truncated: true,
      blobRef: "sha256:full",
      loadFullText: async () => "complete body",
      children: (text: string) => createElement("pre", null, text),
    }));

    expect(html).toContain("bounded preview");
    expect(html).toContain("Truncated preview.");
    expect(html).toContain("Expand full entry");
  });
});

describe("ExpandableContent expansion", () => {
  async function expand(loadFullText: () => Promise<string>) {
    const container = document.createElement("div");
    document.body.append(container);
    const root = createRoot(container);
    await act(async () => root.render(createElement(ExpandableContent, {
      text: "bounded preview", truncated: true, blobRef: "sha256:full", loadFullText,
      children: (text: string) => createElement("pre", null, text),
    })));
    const button = [...container.querySelectorAll("button")].find((item) => item.textContent === "Expand full entry")!;
    await act(async () => button.click());
    return { container, unmount: () => act(async () => root.unmount()) };
  }

  it("shows the complete body once loaded", async () => {
    const { container, unmount } = await expand(async () => "complete body");
    expect(container.querySelector("pre")?.textContent).toBe("complete body");
    await unmount();
  });

  it("links to the blob page instead of loading an entry over the budget", async () => {
    const { container, unmount } = await expand(async () => { throw new BlobTooLarge(12 * 1024 ** 2, "/app/u/acme/blobs/abc"); });
    expect(container.textContent).toContain("The full entry is 12 MB, too large to show here.");
    expect(container.querySelector("a")?.getAttribute("href")).toBe("/app/u/acme/blobs/abc");
    expect(container.querySelector("pre")?.textContent).toBe("bounded preview");
    await unmount();
  });
});
