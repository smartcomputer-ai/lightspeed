import { describe, expect, it } from "vitest";
import { splitFrontMatter } from "./front-matter";

describe("splitFrontMatter", () => {
  it("separates a skill's fields from its Markdown", () => {
    const text = "---\nname: explain-repo\ndescription: \"Explain a repository.\"\n---\n\n# Explain\n";
    expect(splitFrontMatter(text)).toEqual({
      raw: "name: explain-repo\ndescription: \"Explain a repository.\"",
      fields: [["name", "explain-repo"], ["description", "Explain a repository."]],
      body: "\n# Explain\n",
    });
  });

  it("keeps a block that is not plain fields as written", () => {
    const result = splitFrontMatter("---\ntags:\n  - a\n---\nText");
    expect(result).toMatchObject({ fields: null, raw: "tags:\n  - a", body: "Text" });
  });

  it("finds none unless the file starts with a fence that is closed", () => {
    expect(splitFrontMatter("# Title\n---\nname: x\n---\n")).toBeNull();
    expect(splitFrontMatter("---\nname: x\n")).toBeNull();
    expect(splitFrontMatter("---\r\nname: x\r\n...\r\nBody")).toMatchObject({ fields: [["name", "x"]], body: "Body" });
  });
});
