import { expect, it } from "vitest";
import { attachmentAccept, attachmentSummary, attachmentType } from "@lightspeed-ai/platform-shared";
import { checkAttachment, unreadableAttachmentsNotice } from "./composer-attachments";

const file = (name: string, type: string, size = 100) => ({ name, type, size });

it("refuses PDFs for an image-only model and admits text documents for a text-only one", () => {
  expect(checkAttachment(file("a.pdf", "application/pdf"), "openai:completions", ["text", "image"], "Gateway model"))
    .toEqual({ refusal: "a.pdf: Gateway model cannot read PDFs." });
  expect(checkAttachment(file("a.png", "image/png"), "openai:completions", ["text", "image"])).toEqual({ mime: "image/png", kind: "image" });
  expect(checkAttachment(file("a.png", "image/png"), "openai:completions", ["text"]))
    .toEqual({ refusal: "a.png: this model cannot read images." });
  expect(checkAttachment(file("notes.md", ""), "openai:completions", ["text"])).toEqual({ mime: "text/markdown", kind: "document" });
});

it("admits every supported type when the model's input types are unknown", () => {
  expect(checkAttachment(file("a.pdf", "application/pdf"), "openai:completions")).toEqual({ mime: "application/pdf", kind: "document" });
  expect(checkAttachment(file("a.png", "image/png"), "anthropic:messages", undefined)).toEqual({ mime: "image/png", kind: "image" });
});

it("limits the file picker and its summary to what the model reads", () => {
  const imagesOnly = attachmentAccept(["text", "image"]).split(",");
  expect(imagesOnly).toContain("image/png");
  expect(imagesOnly).toContain(".md");
  expect(imagesOnly).not.toContain("application/pdf");
  expect(imagesOnly).not.toContain(".pdf");
  expect(attachmentAccept(["text"]).split(",").some((entry) => entry.startsWith("image/"))).toBe(false);
  expect(attachmentAccept(undefined)).toContain("application/pdf");
  expect(attachmentSummary(["text", "image"])).toBe("Images (PNG, JPEG, WebP, GIF) and text files (TXT, Markdown, CSV, JSON)");
  expect(attachmentSummary(["text"])).toBe("Text files (TXT, Markdown, CSV, JSON)");
  expect(attachmentSummary(["text", "image", "pdf"])).toBe("Images (PNG, JPEG, WebP, GIF), PDFs, and text files (TXT, Markdown, CSV, JSON)");
  expect(attachmentSummary(undefined)).toBe("Images (PNG, JPEG, WebP, GIF), PDFs, and text files (TXT, Markdown, CSV, JSON)");
  expect(attachmentType("application/pdf", "a.pdf")?.label).toBe("PDF");
});

it("names attachments a newly chosen model cannot read", () => {
  const items = [{ name: "a.pdf", mime: "application/pdf" }, { name: "b.png", mime: "image/png" }, { name: "c.txt", mime: "text/plain" }];
  expect(unreadableAttachmentsNotice(items, ["text", "image"], "Flash")).toBe("Remove the PDFs: Flash cannot read PDFs.");
  expect(unreadableAttachmentsNotice(items, ["text"], undefined)).toBe("Remove the images and PDFs: this model cannot read images or PDFs.");
  expect(unreadableAttachmentsNotice(items, undefined, "Flash")).toBeUndefined();
  expect(unreadableAttachmentsNotice(items.slice(2), ["text"], "Flash")).toBeUndefined();
});

it("rechecks size limits when changing a draft's provider", () => {
  const image = [{ name: "diagram.png", mime: "image/png", size: 6 * 1024 * 1024 }];
  expect(unreadableAttachmentsNotice(image, ["image"], "Gateway", "openai:responses")).toBeUndefined();
  expect(unreadableAttachmentsNotice(image, ["image"], "Other model", "anthropic:messages"))
    .toBe("Remove diagram.png or change the model. Other model accepts PNG files up to 5.0 MB.");
});
