/// A rehype pass for text that is still being revealed: it marks the words
/// that just appeared so index.css can fade them in.
///
/// Words are marked by where they sit in the markdown source, not by when
/// their element mounts. Markdown restructures itself as it grows (a closing
/// `**` turns plain words into a bold run, and React remounts them); a fade
/// tied to mounting would play a second time over text already read.

export const STREAM_WORD_CLASS = "stream-word";

interface Point { offset?: number }
interface TreeNode {
  type: string;
  tagName?: string;
  value?: string;
  children?: TreeNode[];
  properties?: Record<string, unknown>;
  position?: { start: Point; end: Point };
}

const WORD = /\s*\S+\s*/g;

/// `from` is the source offset where new text begins. Every word of a block
/// that reaches past it gets its own span, new or not: a word's element then
/// keeps its place among its siblings while the text grows, so a running
/// fade is never handed to another word. Blocks that ended before `from`
/// stay untouched, as does everything once the reveal is over.
export function rehypeStreamWords({ from }: { from: number }) {
  return (tree: TreeNode): void => {
    for (const block of tree.children ?? []) {
      const end = block.position?.end.offset;
      if (block.type === "element" && end !== undefined && end > from) wrapWords(block, from);
    }
  };
}

function wrapWords(parent: TreeNode, from: number): void {
  // Code blocks keep their exact text; they are paced but never faded.
  if (parent.tagName === "pre" || !parent.children) return;
  const children: TreeNode[] = [];
  for (const child of parent.children) {
    if (child.type === "element") {
      if (child.tagName === "code") {
        // Inline code enters as one piece, chip and all.
        const start = child.position?.start.offset;
        if (start !== undefined && start >= from) {
          child.properties = { ...child.properties, className: [STREAM_WORD_CLASS] };
        }
      } else {
        wrapWords(child, from);
      }
      children.push(child);
      continue;
    }
    const base = child.type === "text" ? child.position?.start.offset : undefined;
    const words = base === undefined || !child.value ? [] : [...child.value.matchAll(WORD)];
    if (base === undefined || !words.length) {
      children.push(child);
      continue;
    }
    for (const word of words) {
      // A word sits where its first letter does, after any leading space.
      // Escapes and entities shift it by a few characters at most.
      const start = base + word.index + word[0].length - word[0].trimStart().length;
      children.push({
        type: "element",
        tagName: "span",
        properties: start >= from ? { className: [STREAM_WORD_CLASS] } : {},
        children: [{ type: "text", value: word[0] }],
      });
    }
  }
  parent.children = children;
}
