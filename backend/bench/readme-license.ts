import { createHash } from "node:crypto";

export type ReadmeLicenseText = { name: string; content: string; hash: string };

const sha256 = (value: string) => createHash("sha256").update(value, "utf8").digest("hex");

type MarkdownHeading = { start: number; contentStart: number; title: string };

function markdownHeadings(markdown: string): MarkdownHeading[] {
  const lines = markdown.match(/[^\n]*\n|[^\n]+$/g) ?? [];
  const headings: MarkdownHeading[] = [];
  let offset = 0;
  let fence: { marker: "`" | "~"; length: number } | undefined;

  for (let index = 0; index < lines.length; index += 1) {
    const rawLine = lines[index]!;
    const line = rawLine.replace(/\r?\n$/, "");
    const lineStart = offset;
    const lineEnd = offset + rawLine.length;

    if (fence) {
      const close = new RegExp(`^ {0,3}${fence.marker}{${fence.length},}[ \\t]*$`);
      if (close.test(line)) fence = undefined;
      offset = lineEnd;
      continue;
    }

    const fenceOpen = line.match(/^ {0,3}(`{3,}|~{3,})(.*)$/);
    if (fenceOpen && !(fenceOpen[1]!.startsWith("`") && fenceOpen[2]!.includes("`"))) {
      fence = { marker: fenceOpen[1]![0] as "`" | "~", length: fenceOpen[1]!.length };
      offset = lineEnd;
      continue;
    }

    const atx = line.match(/^ {0,3}(#{1,6})(?:[ \t]+|$)(.*?)\s*#*\s*$/);
    if (atx) {
      const title = atx[2]!.replace(/[ \t]+#+[ \t]*$/, "").trim();
      headings.push({ start: lineStart, contentStart: lineEnd, title });
      offset = lineEnd;
      continue;
    }

    const setext = lines[index + 1]?.replace(/\r?\n$/, "").match(/^ {0,3}(=+|-+)[ \t]*$/);
    if (setext && line.trim()) {
      const nextLineEnd = lineEnd + lines[index + 1]!.length;
      headings.push({ start: lineStart, contentStart: nextLineEnd, title: line.trim() });
      offset = lineEnd;
      continue;
    }

    offset = lineEnd;
  }
  return headings;
}

const completeMitTerms = [
  "permission is hereby granted, free of charge, to any person obtaining a copy",
  "the above copyright notice and this permission notice shall be included in all copies or substantial portions of the software",
  'the software is provided "as is", without warranty of any kind, express or implied, including but not limited to the warranties of merchantability, fitness for a particular purpose and NONINFRINGEMENT'.toLowerCase(),
  "in no event shall the authors or copyright holders be liable for any claim, damages or other liability",
  "out of or in connection with the software or the use or other dealings in the software.",
];

/** Return a README license section only when it includes the complete MIT terms. */
export const extractReadmeLicenseText = (readme: string, declaredLicense?: string): ReadmeLicenseText | undefined => {
  if (declaredLicense !== "MIT") return undefined;
  const headings = markdownHeadings(readme);
  for (let index = 0; index < headings.length; index += 1) {
    const heading = headings[index]!;
    if (!/(?:^|\b)licen[cs]e(?:\b|$)/i.test(heading.title)) continue;
    const end = headings[index + 1]?.start ?? readme.length;
    const content = readme.slice(heading.contentStart, end).trim();
    const normalized = content.replace(/\s+/g, " ").toLowerCase();
    if (!normalized.endsWith("in the software.")
      || completeMitTerms.some((term) => !normalized.includes(term))) continue;
    return {
      name: "README.md#License",
      content,
      hash: sha256(content),
    };
  }
  return undefined;
};
