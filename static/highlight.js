"use strict";

/*
 * Tiny dependency-free syntax highlighter for dockrs.
 * Supports YAML (compose files) and dotenv (.env*) files; everything else
 * is rendered as escaped plain text. Exposed as window.DOCKRS_HL.
 */

const DOCKRS_HL = (() => {
  const ESCAPES = { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" };
  const esc = (s) => String(s).replace(/[&<>"']/g, (c) => ESCAPES[c]);
  const span = (cls, text) => `<span class="${cls}">${esc(text)}</span>`;
  const plain = (text) => esc(text);

  /* ---------- shared helpers ---------- */

  // Scan a line from `from` onward, coloring tokens matched by `re`.
  // `g` maps token kinds to capture-group numbers (null = not supported):
  //   [string, interp, anchor, comment, konst, number, block]
  // '#' only starts a comment at EOL or after whitespace.
  function scanValue(line, re, from, g) {
    let out = "";
    let last = from;
    re.lastIndex = from;
    let m;
    while ((m = re.exec(line)) !== null) {
      const str = g[0] !== null ? m[g[0]] : undefined;
      const interp = g[1] !== null ? m[g[1]] : undefined;
      const anchor = g[2] !== null ? m[g[2]] : undefined;
      const comment = g[3] !== null ? m[g[3]] : undefined;
      const konst = g[4] !== null ? m[g[4]] : undefined;
      const num = g[5] !== null ? m[g[5]] : undefined;
      const block = g[6] !== null ? m[g[6]] : undefined;
      if (comment !== undefined && m.index > 0 && !/\s/.test(line[m.index - 1])) {
        continue; // '#' inside a word is literal
      }
      out += plain(line.slice(last, m.index));
      if (str !== undefined) out += span("tk-str", str);
      else if (interp !== undefined) out += span("tk-interp", interp);
      else if (anchor !== undefined) out += span("tk-anchor", anchor);
      else if (comment !== undefined) out += span("tk-com", comment);
      else if (konst !== undefined) out += span("tk-const", konst);
      else if (num !== undefined) out += span("tk-num", num);
      else if (block !== undefined) out += span("tk-const", block);
      last = m.index + m[0].length;
      if (m[0].length === 0) re.lastIndex++;
    }
    out += plain(line.slice(last));
    return out;
  }

  const indentOf = (line) => line.length - line.trimStart().length;

  /* ---------- YAML ---------- */

  // Key at line start (optional list dashes), colon followed by whitespace
  // or EOL. Keys starting with a quote are not treated as keys.
  const KEY_RE = /^(\s*(?:-\s+)?)((?:[^:#\s"'][^:]*)?):(?=\s|$)/;
  const VAL_RE =
    /("(?:[^"\\]|\\.)*"?|'[^']*'?)|(\$\{[^}\n]*\})|([&*][\w.-]+)|(#[^\n]*)|(\b(?:true|false|null|yes|no|on|off|~)\b)|(-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)|([|>][+-]?\d*)/g;
  const YAML_GROUPS = [1, 2, 3, 4, 5, 6, 7];

  function highlightYaml(code) {
    const out = [];
    // While inside a block scalar (| or >), deeper-indented lines form one
    // big string until the indent drops back.
    let blockIndent = null;

    for (const line of code.split("\n")) {
      if (blockIndent !== null) {
        if (line.trim() === "" || indentOf(line) > blockIndent) {
          out.push(span("tk-str", line));
          continue;
        }
        blockIndent = null;
      }

      const m = line.match(KEY_RE);
      if (m && m[2] !== "") {
        // Split an optional "- " dash prefix off the indent group.
        let html = "";
        const dash = m[1].match(/^(.*?)(-\s+)$/);
        if (dash) {
          html += plain(dash[1]) + span("tk-punct", dash[2]);
        } else {
          html += plain(m[1]);
        }
        html += span("tk-key", m[2]) + span("tk-punct", ":");
        html += scanValue(line, VAL_RE, m[0].length, YAML_GROUPS);
        out.push(html);
        if (/^[|>][+-]?\d*$/.test(line.slice(m[0].length).trim())) {
          blockIndent = indentOf(line);
        }
        continue;
      }

      // Bare list item: "- value"
      const dash = line.match(/^(\s*)(-\s+)(.*)$/);
      if (dash) {
        out.push(
          plain(dash[1]) +
            span("tk-punct", dash[2]) +
            scanValue(line, VAL_RE, dash[1].length + dash[2].length, YAML_GROUPS)
        );
        continue;
      }

      const t = line.trimStart();
      if (t.startsWith("#")) {
        out.push(plain(line.slice(0, line.length - t.length)) + span("tk-com", t));
      } else if (line === "---" || line === "..." || line.startsWith("--- ") || line.startsWith("... ")) {
        out.push(span("tk-const", line));
      } else {
        out.push(plain(line));
      }
    }
    return out.join("\n");
  }

  /* ---------- dotenv ---------- */

  const ENV_LINE_RE = /^(\s*)((?:export)\s+)?([A-Za-z_][A-Za-z0-9_.]*)(\s*=)(.*)$/;
  const ENV_VAL_RE = /("(?:[^"\\]|\\.)*"?|'[^']*'?)|(\$\{[^}\n]*\}|\$[A-Za-z_][A-Za-z0-9_]*)|(#[^\n]*)/g;
  const ENV_GROUPS = [1, 2, null, 3, null, null, null];

  function highlightEnv(code) {
    return code
      .split("\n")
      .map((line) => {
        const m = line.match(ENV_LINE_RE);
        if (m) {
          let html = plain(m[1]);
          if (m[2]) html += span("tk-const", m[2].trimEnd());
          html += span("tk-key", m[3]) + span("tk-punct", m[4]);
          // m[5] holds the value; scan it starting right after '='.
          const valueFrom = line.length - m[5].length;
          return html + scanValue(line, ENV_VAL_RE, valueFrom, ENV_GROUPS);
        }
        const t = line.trimStart();
        if (t.startsWith("#")) {
          return plain(line.slice(0, line.length - t.length)) + span("tk-com", t);
        }
        return plain(line);
      })
      .join("\n");
  }

  /* ---------- dispatch ---------- */

  function langFor(path) {
    const base = String(path).split("/").pop().toLowerCase();
    if (base === ".env" || base.endsWith(".env") || base.startsWith(".env.")) return "env";
    if (base.endsWith(".yml") || base.endsWith(".yaml")) return "yaml";
    return "text";
  }

  function highlight(code, lang) {
    if (lang === "yaml") return highlightYaml(code);
    if (lang === "env") return highlightEnv(code);
    return plain(code);
  }

  return { highlight, langFor };
})();