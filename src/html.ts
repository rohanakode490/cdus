/** Markup that is already safe to assign to innerHTML. */
export class SafeHtml {
  constructor(readonly value: string) {}
}

/** Marks our own constant markup (SVG icons) as safe. Never pass outside data. */
export const raw = (markup: string) => new SafeHtml(markup);

const ENTITIES: Record<string, string> = { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" };

/** Escapes every interpolated value unless it is SafeHtml. Always quote attributes. */
export function html(strings: TemplateStringsArray, ...values: unknown[]): SafeHtml {
  const escape = (v: unknown) =>
    v instanceof SafeHtml ? v.value : String(v).replace(/[&<>"']/g, (c) => ENTITIES[c]);
  return new SafeHtml(strings.reduce((out, s, i) => out + escape(values[i - 1]) + s));
}

const allow = (pattern: RegExp) => (url: unknown) =>
  typeof url === "string" && pattern.test(url) ? url : "";

export const safeLinkUrl = allow(/^https?:/i);
export const safeImageUrl = allow(/^(https?:|asset:|data:image\/)/i);
