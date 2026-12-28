(() => {
  const KEYWORDS = new Set([
    'module', 'import', 'export', 'actor', 'state', 'struct', 'enum', 'codec',
    'try', 'catch', 'case', 'of', 'if', 'end', 'for', 'in', 'while', 'defer', 'return',
    'spawn', 'send', 'call', 'stop', 'child', 'clone', 'receive', 'after',
    'when', 'andalso', 'orelse', 'not', 'true', 'false', 'as'
  ]);

  const TYPES = new Set([
    'u8', 'u16', 'u32', 'u64', 'u128', 'i8', 'i16', 'i32', 'i64', 'i128',
    'f32', 'f64', 'bool', 'String', 'Binary', 'Json', 'Dynamic', 'Term',
    'Vec', 'Map', 'Set', 'Option', 'Result', 'ActorRef', 'ChildRef', 'Pid', 'Ref',
    'Some', 'None', 'Ok', 'Err'
  ]);

  function escapeHtml(raw: string): string {
    return String(raw)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function highlightHtml(source: string): string {
    const out: string[] = [];
    const n = source.length;
    let i = 0;

    while (i < n) {
      const ch = source[i];
      const next = i + 1 < n ? source[i + 1] : '';

      // Line comments: // or %%
      if ((ch === '/' && next === '/') || (ch === '%' && next === '%')) {
        let end = source.indexOf('\n', i);
        if (end < 0) end = n;
        out.push(`<span class="tok-cmt">${escapeHtml(source.slice(i, end))}</span>`);
        i = end;
        continue;
      }

      // Double-quoted strings
      if (ch === '"') {
        let j = i + 1;
        while (j < n) {
          if (source[j] === '\\') { j += 2; continue; }
          if (source[j] === '"') { j += 1; break; }
          j += 1;
        }
        out.push(`<span class="tok-str">${escapeHtml(source.slice(i, j))}</span>`);
        i = j;
        continue;
      }

      // Single-quoted atoms: 'ok', 'forum_bus'
      if (ch === '\'') {
        let j = i + 1;
        while (j < n && source[j] !== '\'' && source[j] !== '\n') {
          if (source[j] === '\\') { j += 2; continue; }
          j += 1;
        }
        if (j < n && source[j] === '\'') {
          j += 1;
          out.push(`<span class="tok-atom">${escapeHtml(source.slice(i, j))}</span>`);
          i = j;
          continue;
        }
      }

      // Multi-char Cel operators: <<, >>, |>>, |>, ->, ::, ??
      const two = source.slice(i, i + 2);
      const three = source.slice(i, i + 3);
      if (three === '|>>') {
        out.push(`<span class="tok-op">${escapeHtml(three)}</span>`);
        i += 3;
        continue;
      }
      if (two === '<<' || two === '>>' || two === '|>' || two === '->' || two === '::' || two === '??') {
        out.push(`<span class="tok-op">${escapeHtml(two)}</span>`);
        i += 2;
        continue;
      }

      // Numbers
      if (ch >= '0' && ch <= '9') {
        let j = i + 1;
        while (j < n && /[0-9_xXa-fA-F.]/.test(source[j])) j += 1;
        out.push(`<span class="tok-num">${escapeHtml(source.slice(i, j))}</span>`);
        i = j;
        continue;
      }

      // Identifiers / keywords / nominal types
      if (/[A-Za-z_]/.test(ch)) {
        let j = i + 1;
        while (j < n && /[A-Za-z0-9_?]/.test(source[j])) j += 1;
        const word = source.slice(i, j);
        if (KEYWORDS.has(word)) {
          out.push(`<span class="tok-kw">${escapeHtml(word)}</span>`);
        } else if (TYPES.has(word) || /^[A-Z]/.test(word)) {
          out.push(`<span class="tok-type">${escapeHtml(word)}</span>`);
        } else {
          out.push(escapeHtml(word));
        }
        i = j;
        continue;
      }

      out.push(escapeHtml(ch));
      i += 1;
    }

    return out.join('');
  }

  function detectSandboxMode(source: string): 'program' | 'snippet' {
    const cleaned = source.replace(/\/\/[^\n]*/g, '').replace(/%%[^\n]*/g, '');
    if (/\bmodule\s+[A-Za-z0-9_.]+\s*\./.test(cleaned) || /\bmain\s*\(/.test(cleaned)) {
      return 'program';
    }
    return 'snippet';
  }

  window.CelCode = {
    escapeHtml,
    highlightHtml,
    detectSandboxMode,
  };
})();
