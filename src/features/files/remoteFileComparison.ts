export const COMPARISON_TEXT_BYTES = 2 * 1024 * 1024;

export function isAbsoluteComparisonPath(path: string) {
  return path.startsWith("/") && !/[\p{Cc}\u2028\u2029]/u.test(path);
}

export async function readLocalComparisonText(file: Pick<File, "size" | "arrayBuffer">) {
  if (file.size > COMPARISON_TEXT_BYTES) throw new Error("size");
  const bytes = await file.arrayBuffer();
  if (bytes.byteLength > COMPARISON_TEXT_BYTES) throw new Error("size");
  const text = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  if (text.includes("\0")) throw new Error("binary");
  return text;
}
