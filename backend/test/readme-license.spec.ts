import { describe, expect, it } from "bun:test";

import { extractReadmeLicenseText } from "../bench/readme-license";

const mitTerms = [
  "The MIT License (MIT)",
  "Copyright (c) 2014 Example Author",
  "Permission is hereby granted, free of charge, to any person obtaining a copy of this software",
  "The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.",
  'THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.',
  "IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.",
].join("\n");

describe("extractReadmeLicenseText", () => {
  it("extracts complete MIT terms without crossing markdown sections or code fences", () => {
    const readme = [
      "# package",
      "",
      "~~~markdown",
      "## License",
      mitTerms,
      "~~~",
      "",
      "## license",
      "",
      mitTerms,
      "",
      "### Changelog",
      "later content must not enter the notice",
      "",
      "## More",
    ].join("\n");
    const extracted = extractReadmeLicenseText(readme, "MIT");
    expect(extracted?.name).toBe("README.md#License");
    expect(extracted?.content).toContain("Copyright (c) 2014 Example Author");
    expect(extracted?.content).not.toContain("later content");
    expect(extracted?.hash).toMatch(/^[a-f0-9]{64}$/);
  });

  it("supports a setext License heading", () => {
    const readme = ["License", "-------", "", mitTerms, "", "Changelog", "----------"].join("\n");
    expect(extractReadmeLicenseText(readme, "MIT")?.content).toContain("Permission is hereby granted");
  });

  it("does not treat an MIT label or truncated terms as complete license text", () => {
    expect(extractReadmeLicenseText("## License\n\nMIT\n", "MIT")).toBeUndefined();
    const truncated = ["## License", "", ...mitTerms.split("\n").slice(0, 4), "", "## More"].join("\n");
    expect(extractReadmeLicenseText(truncated, "MIT")).toBeUndefined();
  });

  it("does not infer terms for a different declared license", () => {
    const readme = ["## License", "", mitTerms].join("\n");
    expect(extractReadmeLicenseText(readme, "(MIT OR Apache-2.0)")).toBeUndefined();
  });
});
