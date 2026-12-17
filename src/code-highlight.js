// Explicit grammar selection, not a whole-bundle guessing pass on untrusted text.
importScripts("./vendor/highlight.min.js");

const codeLanguages = new Map(Object.entries({
  js: "javascript", mjs: "javascript", cjs: "javascript", jsx: "javascript",
  ts: "typescript", mts: "typescript", cts: "typescript", tsx: "typescript",
  py: "python", pyw: "python", rs: "rust", go: "go", cs: "csharp",
  java: "java", kt: "kotlin", kts: "kotlin",
  c: "c", h: "cpp", cpp: "cpp", hpp: "cpp", cc: "cpp", cxx: "cpp",
  rb: "ruby", php: "php", swift: "swift",
  sh: "bash", bash: "bash", zsh: "bash", sql: "sql", lua: "lua",
  html: "xml", htm: "xml", xml: "xml", vue: "xml", svelte: "xml", xaml: "xml",
  css: "css", scss: "scss", less: "less", makefile: "makefile",
}));

self.onmessage = ({ data: { name, source } }) => {
  const lower = name.toLowerCase();
  const extension = lower.includes(".") ? lower.split(".").pop() : lower;
  const language = codeLanguages.get(extension);
  if (!language || source.length > 64 * 1024) {
    self.postMessage(null);
    return;
  }
  try {
    self.postMessage(hljs.highlight(source, { language, ignoreIllegals: true }).value);
  } catch {
    self.postMessage(null);
  }
};
