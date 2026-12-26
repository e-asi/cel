(() => {
  function isSafeHref(rawUrl: string): boolean {
    const trimmed = rawUrl.trim();
    return (
      trimmed.startsWith('https://')
      || trimmed.startsWith('http://')
      || trimmed.startsWith('#/')
    );
  }

  function appendInlineNodes(parent: HTMLElement, text: string): void {
    // Tokenize inline code `...`, bold **...**, and safe markdown links [label](url) using pure DOM nodes.
    const pattern = /(`[^`\n]+`)|(\*\*[^*\n]+\*\*)|(\[([^\]\n]+)\]\(([^)\s]+)\))/g;
    let lastIndex = 0;
    let match: RegExpExecArray | null;

    while ((match = pattern.exec(text)) !== null) {
      if (match.index > lastIndex) {
        parent.appendChild(document.createTextNode(text.slice(lastIndex, match.index)));
      }
      if (match[1]) {
        const codeEl = document.createElement('code');
        codeEl.className = 'inline-code';
        codeEl.textContent = match[1].slice(1, -1);
        parent.appendChild(codeEl);
      } else if (match[2]) {
        const strong = document.createElement('strong');
        strong.textContent = match[2].slice(2, -2);
        parent.appendChild(strong);
      } else if (match[3]) {
        const label = match[4] || '';
        const url = match[5] || '';
        if (isSafeHref(url)) {
          const a = document.createElement('a');
          a.href = url.trim();
          if (!url.trim().startsWith('#/')) {
            a.target = '_blank';
            a.rel = 'noopener noreferrer';
          }
          a.textContent = label;
          parent.appendChild(a);
        } else {
          parent.appendChild(document.createTextNode(match[0]));
        }
      }
      lastIndex = pattern.lastIndex;
    }

    if (lastIndex < text.length) {
      parent.appendChild(document.createTextNode(text.slice(lastIndex)));
    }
  }

  function buildCodeBlockCard(
    langTag: string,
    code: string,
    opts: {
      lang: 'zh' | 'en';
      sandboxEnabled: boolean;
      onRunCode?: (source: string) => void;
    }
  ): HTMLElement {
    const normLang = (langTag || '').trim().toLowerCase();
    const isCer = normLang === 'cer' || normLang === 'cel';

    const card = document.createElement('div');
    card.className = 'cer-block-card';

    const bar = document.createElement('div');
    bar.className = 'cer-block-bar';

    const tagSpan = document.createElement('span');
    tagSpan.className = 'cer-lang-tag';
    tagSpan.textContent = isCer ? 'cel (.cer)' : (normLang || 'code');
    bar.appendChild(tagSpan);

    const actions = document.createElement('div');
    actions.className = 'cer-block-actions';

    const copyBtn = document.createElement('button');
    copyBtn.type = 'button';
    copyBtn.className = 'btn btn-sm';
    copyBtn.textContent = opts.lang === 'zh' ? '复制' : 'Copy';
    copyBtn.addEventListener('click', () => {
      if (navigator.clipboard && navigator.clipboard.writeText) {
        void navigator.clipboard.writeText(code);
      }
      copyBtn.textContent = opts.lang === 'zh' ? '✓ 已复制' : '✓ Copied';
      setTimeout(() => {
        copyBtn.textContent = opts.lang === 'zh' ? '复制' : 'Copy';
      }, 1400);
    });
    actions.appendChild(copyBtn);

    if (isCer && opts.onRunCode) {
      const runBtn = document.createElement('button');
      runBtn.type = 'button';
      runBtn.className = 'btn btn-primary btn-sm btn-run-cer';
      runBtn.disabled = !opts.sandboxEnabled;
      runBtn.textContent = opts.lang === 'zh' ? '▶ 在沙箱中运行' : '▶ Run in Sandbox';
      runBtn.addEventListener('click', () => {
        if (opts.onRunCode) opts.onRunCode(code);
      });
      actions.appendChild(runBtn);
    }

    bar.appendChild(actions);
    card.appendChild(bar);

    const pre = document.createElement('pre');
    pre.className = 'cer-pre';
    const codeEl = document.createElement('code');
    if (isCer && window.CelCode) {
      // Safe: highlightHtml strictly HTML-escapes every character slice before wrapping token spans.
      codeEl.innerHTML = window.CelCode.highlightHtml(code);
    } else {
      codeEl.textContent = code;
    }
    pre.appendChild(codeEl);
    card.appendChild(pre);
    return card;
  }

  function renderProseSegment(container: HTMLElement, text: string): void {
    const lines = text.replace(/\r\n/g, '\n').split('\n');
    let i = 0;

    while (i < lines.length) {
      const rawLine = lines[i];
      const trimmed = rawLine.trim();
      if (!trimmed) {
        i += 1;
        continue;
      }

      // Headings: # .. ####
      const headingMatch = /^(#{1,4})\s+(.+)$/.exec(trimmed);
      if (headingMatch) {
        const level = Math.min(4, headingMatch[1].length + 1);
        const h = document.createElement(`h${level}`);
        appendInlineNodes(h, headingMatch[2]);
        container.appendChild(h);
        i += 1;
        continue;
      }

      // Blockquote: > ...
      if (trimmed.startsWith('>')) {
        const quoteLines: string[] = [];
        while (i < lines.length && lines[i].trim().startsWith('>')) {
          quoteLines.push(lines[i].trim().replace(/^>\s?/, ''));
          i += 1;
        }
        const bq = document.createElement('blockquote');
        appendInlineNodes(bq, quoteLines.join(' '));
        container.appendChild(bq);
        continue;
      }

      // Unordered list: - or *
      if (/^[-*]\s+/.test(trimmed)) {
        const ul = document.createElement('ul');
        while (i < lines.length && /^[-*]\s+/.test(lines[i].trim())) {
          const li = document.createElement('li');
          appendInlineNodes(li, lines[i].trim().replace(/^[-*]\s+/, ''));
          ul.appendChild(li);
          i += 1;
        }
        container.appendChild(ul);
        continue;
      }

      // Ordered list: 1. ...
      if (/^\d+\.\s+/.test(trimmed)) {
        const ol = document.createElement('ol');
        while (i < lines.length && /^\d+\.\s+/.test(lines[i].trim())) {
          const li = document.createElement('li');
          appendInlineNodes(li, lines[i].trim().replace(/^\d+\.\s+/, ''));
          ol.appendChild(li);
          i += 1;
        }
        container.appendChild(ol);
        continue;
      }

      // Standard paragraph
      const paraLines: string[] = [];
      while (
        i < lines.length
        && lines[i].trim() !== ''
        && !/^(#{1,4})\s+/.test(lines[i].trim())
        && !lines[i].trim().startsWith('>')
        && !/^[-*]\s+/.test(lines[i].trim())
        && !/^\d+\.\s+/.test(lines[i].trim())
      ) {
        paraLines.push(lines[i].trim());
        i += 1;
      }
      if (paraLines.length > 0) {
        const p = document.createElement('p');
        appendInlineNodes(p, paraLines.join(' '));
        container.appendChild(p);
      }
    }
  }

  function renderInto(
    container: HTMLElement,
    markdown: string,
    opts: {
      lang: 'zh' | 'en';
      sandboxEnabled: boolean;
      onRunCode?: (source: string) => void;
    }
  ): void {
    container.textContent = '';
    const normalized = String(markdown || '').replace(/\r\n/g, '\n');
    const fenceRegex = /```([A-Za-z0-9_+-]*)[ \t]*\n([\s\S]*?)```/g;
    let lastPos = 0;
    let m: RegExpExecArray | null;

    while ((m = fenceRegex.exec(normalized)) !== null) {
      if (m.index > lastPos) {
        renderProseSegment(container, normalized.slice(lastPos, m.index));
      }
      const langTag = m[1] || '';
      const codeBody = (m[2] || '').replace(/\n$/, '');
      container.appendChild(buildCodeBlockCard(langTag, codeBody, opts));
      lastPos = fenceRegex.lastIndex;
    }

    if (lastPos < normalized.length) {
      renderProseSegment(container, normalized.slice(lastPos));
    }
  }

  window.ForumMarkdown = {
    renderInto,
  };
})();
