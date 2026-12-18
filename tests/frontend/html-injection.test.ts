import { describe, it, expect } from "bun:test";
import { readFileSync } from "fs";
import { resolve } from "path";
import { html, safeLinkUrl, safeImageUrl } from "../../src/html";

const root = resolve(__dirname, "../..");
const mainTs = readFileSync(resolve(root, "src/main.ts"), "utf-8");

describe("html template tag", () => {
  it("escapes markup and both kinds of quote", () => {
    const out = html`<i title="${`"'<img src=x onerror=a()>&`}"></i>`.value;
    expect(out).toBe(`<i title="&quot;&#39;&lt;img src=x onerror=a()&gt;&amp;"></i>`);
  });

  it("does not escape nested html twice", () => {
    const inner = html`<b>${"<"}</b>`;
    expect(html`<p>${inner}${1}</p>`.value).toBe("<p><b>&lt;</b>1</p>");
  });

  it("only links to web addresses", () => {
    expect(safeLinkUrl("https://a.example/x")).toBe("https://a.example/x");
    expect(safeLinkUrl(" JavaScript:alert(1)")).toBe("");
    expect(safeLinkUrl(undefined)).toBe("");
  });

  it("only loads web, data-image and local asset pictures", () => {
    expect(safeImageUrl("data:image/png;base64,AA==")).toBe("data:image/png;base64,AA==");
    expect(safeImageUrl("asset://localhost/a.png")).toBe("asset://localhost/a.png");
    expect(safeImageUrl("data:text/html,<p>")).toBe("");
    expect(safeImageUrl("file:///etc/passwd")).toBe("");
  });
});

describe("page is protected against injected HTML", () => {
  it("builds every non-constant innerHTML with the html tag", () => {
    const unsafe = [...mainTs.matchAll(/\.innerHTML\s*=(?!=)\s*/g)]
      .map((m) => mainTs.slice(m.index! + m[0].length, m.index! + m[0].length + 2000))
      .filter((rhs) => !/^("|html`|displayHtml\.value;|`[^`$]*`)/.test(rhs))
      .map((rhs) => rhs.split("\n")[0]);
    expect(unsafe).toEqual([]);
  });

  it("has no inline event handlers", () => {
    expect(mainTs.match(/\son[a-z]+=["']/g)).toBeNull();
  });

  it("sets a content security policy that blocks inline script", () => {
    const conf = JSON.parse(readFileSync(resolve(root, "src-tauri/tauri.conf.json"), "utf-8"));
    const csp: string = conf.app.security.csp ?? "";
    expect(csp).toContain("script-src 'self'");
    expect(csp.match(/script-src[^;]*/)![0]).not.toContain("unsafe");
  });
});
