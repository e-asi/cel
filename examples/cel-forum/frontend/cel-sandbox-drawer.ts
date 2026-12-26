(() => {
  let originalSource = '';
  let running = false;
  let getLang: () => 'zh' | 'en' = () => 'zh';
  let onQuoteToReply: (source: string) => void = () => {};
  let notify: (msg: string, kind?: 'info' | 'good' | 'error') => void = () => {};

  function el<T extends HTMLElement>(id: string): T {
    return document.getElementById(id) as T;
  }

  function formatBytes(bytes: number): string {
    if (!bytes || bytes < 1024) return `${bytes || 0} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
    return `${(bytes / (1024 * 1024)).toFixed(2)} MiB`;
  }

  function updateModeBadge(source: string): 'program' | 'snippet' {
    const mode = window.CelCode.detectSandboxMode(source);
    const badge = el('sandbox-mode-badge');
    if (badge) {
      badge.textContent = mode === 'program' ? 'mode: program' : 'mode: snippet';
    }
    return mode;
  }

  function renderIdleHint(): void {
    const box = el('sandbox-output');
    if (!box) return;
    box.textContent = '';
    const p = document.createElement('div');
    p.className = 'sandbox-stats-row';
    p.textContent = getLang() === 'zh'
      ? '点击上方「▶ 立即运行」在 --no-io Cranelift JIT 隔离沙箱中验证当前代码。'
      : 'Click "▶ Run Now" to execute in the isolated --no-io Cranelift JIT sandbox.';
    box.appendChild(p);
  }

  function renderReport(report: SandboxRunReport, elapsedMs: number): void {
    const box = el('sandbox-output');
    if (!box) return;
    box.textContent = '';
    const zh = getLang() === 'zh';

    const statsRow = document.createElement('div');
    statsRow.className = 'sandbox-stats-row';

    const statusBadge = document.createElement('span');
    statusBadge.className = report.ok ? 'badge badge-good' : 'badge badge-warn';
    statusBadge.textContent = report.ok
      ? (zh ? '✓ 执行成功' : '✓ Execution OK')
      : (zh ? '✕ 编译或运行诊断' : '✕ Diagnostics');
    statsRow.appendChild(statusBadge);

    const wallSpan = document.createElement('span');
    wallSpan.textContent = `${elapsedMs} ms`;
    statsRow.appendChild(wallSpan);

    if (report.stats) {
      if (report.stats.backend) {
        const b = document.createElement('span');
        b.textContent = `backend: ${report.stats.backend}`;
        statsRow.appendChild(b);
      }
      if (typeof report.stats.fuelUsed === 'number') {
        const f = document.createElement('span');
        f.textContent = `fuel: ${report.stats.fuelUsed}`;
        statsRow.appendChild(f);
      }
      if (typeof report.stats.peakLogicalMemoryBytes === 'number') {
        const m = document.createElement('span');
        m.textContent = `mem: ${formatBytes(report.stats.peakLogicalMemoryBytes)}`;
        statsRow.appendChild(m);
      }
    }
    box.appendChild(statsRow);

    if (report.stdout && report.stdout.length > 0) {
      const lbl = document.createElement('div');
      lbl.className = 'field-label';
      lbl.textContent = 'stdout';
      box.appendChild(lbl);

      const pre = document.createElement('pre');
      pre.className = 'sandbox-console';
      pre.textContent = report.stdout;
      box.appendChild(pre);
    }

    if (report.ok && report.result !== undefined && report.result !== null) {
      const lbl = document.createElement('div');
      lbl.className = 'field-label';
      const rType = report.resultType || report.result.type || 'Value';
      lbl.textContent = `${zh ? '返回值' : 'Return Value'} (${rType})`;
      box.appendChild(lbl);

      const pre = document.createElement('pre');
      pre.className = 'sandbox-console';
      const rawVal = report.result.value !== undefined ? report.result.value : report.result;
      pre.textContent = typeof rawVal === 'string' ? rawVal : JSON.stringify(rawVal, null, 2);
      box.appendChild(pre);
    }

    if (Array.isArray(report.diagnostics) && report.diagnostics.length > 0) {
      for (const d of report.diagnostics) {
        const pre = document.createElement('pre');
        pre.className = 'sandbox-console sandbox-diag-error';
        const loc = d.line ? `[L${d.line}${d.column ? ':' + d.column : ''}] ` : '';
        const codeTag = d.code ? `${d.code}: ` : '';
        pre.textContent = `${loc}${codeTag}${d.message}`;
        box.appendChild(pre);
      }
    }
  }

  async function executeCurrent(): Promise<void> {
    if (running) return;
    const ta = el<HTMLTextAreaElement>('sandbox-textarea');
    const runBtn = el<HTMLButtonElement>('btn-sandbox-run');
    if (!ta || !runBtn) return;

    const source = ta.value;
    if (!source.trim()) return;
    const mode = updateModeBadge(source);
    running = true;
    runBtn.disabled = true;
    const zh = getLang() === 'zh';
    runBtn.textContent = zh ? '⏳ JIT 执行中…' : '⏳ Running…';

    const t0 = Date.now();
    try {
      const report = await window.ForumApi.runSandbox(mode, source);
      renderReport(report, Date.now() - t0);
    } catch (err) {
      renderReport({
        ok: false,
        diagnostics: [{ message: err instanceof Error ? err.message : String(err) }],
      }, Date.now() - t0);
    } finally {
      running = false;
      runBtn.disabled = false;
      runBtn.textContent = zh ? '▶ 立即运行 (Ctrl+Enter)' : '▶ Run Now (Ctrl+Enter)';
    }
  }

  function syncDrawerLabels(): void {
    const zh = getLang() === 'zh';
    const titleEl = el('sandbox-drawer-title');
    const closeBtn = el('btn-sandbox-close');
    const runBtn = el('btn-sandbox-run');
    const resetBtn = el('btn-sandbox-reset');
    const quoteBtn = el('btn-sandbox-quote');
    if (titleEl) titleEl.textContent = zh ? 'Cel 帖内代码隔离沙箱' : 'Cel In-Post Isolated Sandbox';
    if (closeBtn) closeBtn.textContent = zh ? '✕ 关闭' : '✕ Close';
    if (runBtn && !running) runBtn.textContent = zh ? '▶ 立即运行 (Ctrl+Enter)' : '▶ Run Now (Ctrl+Enter)';
    if (resetBtn) resetBtn.textContent = zh ? '↺ 还原帖内原代码' : '↺ Reset Original';
    if (quoteBtn) quoteBtn.textContent = zh ? '❝ 引用代码到回复框' : '❝ Quote to Reply';
  }

  function openWithCode(source: string): void {
    originalSource = source;
    syncDrawerLabels();
    const backdrop = el('sandbox-backdrop');
    const drawer = el('sandbox-drawer');
    const ta = el<HTMLTextAreaElement>('sandbox-textarea');
    if (!backdrop || !drawer || !ta) return;

    ta.value = source;
    updateModeBadge(source);
    backdrop.classList.remove('hidden');
    drawer.classList.remove('hidden');
    renderIdleHint();
    void executeCurrent();
  }

  function close(): void {
    const backdrop = el('sandbox-backdrop');
    const drawer = el('sandbox-drawer');
    if (backdrop) backdrop.classList.add('hidden');
    if (drawer) drawer.classList.add('hidden');
  }

  function init(opts: {
    getLang: () => 'zh' | 'en';
    onQuoteToReply: (source: string) => void;
    notify: (msg: string, kind?: 'info' | 'good' | 'error') => void;
  }): void {
    getLang = opts.getLang;
    onQuoteToReply = opts.onQuoteToReply;
    notify = opts.notify;

    const backdrop = el('sandbox-backdrop');
    const closeBtn = el('btn-sandbox-close');
    const runBtn = el('btn-sandbox-run');
    const resetBtn = el('btn-sandbox-reset');
    const quoteBtn = el('btn-sandbox-quote');
    const ta = el<HTMLTextAreaElement>('sandbox-textarea');

    if (backdrop) backdrop.addEventListener('click', close);
    if (closeBtn) closeBtn.addEventListener('click', close);
    if (runBtn) runBtn.addEventListener('click', () => { void executeCurrent(); });
    if (resetBtn && ta) {
      resetBtn.addEventListener('click', () => {
        ta.value = originalSource;
        updateModeBadge(originalSource);
        renderIdleHint();
      });
    }
    if (quoteBtn && ta) {
      quoteBtn.addEventListener('click', () => {
        onQuoteToReply(ta.value);
        close();
        notify(
          getLang() === 'zh' ? '已将沙箱代码插入回复框' : 'Quoted sandbox code into reply box',
          'good'
        );
      });
    }
    if (ta) {
      ta.addEventListener('input', () => { updateModeBadge(ta.value); });
      ta.addEventListener('keydown', (ev: KeyboardEvent) => {
        if ((ev.ctrlKey || ev.metaKey) && ev.key === 'Enter') {
          ev.preventDefault();
          void executeCurrent();
        }
      });
    }
  }

  window.CelSandboxDrawer = {
    init,
    openWithCode,
    close,
  };
})();
