"use strict";
(() => {
    'use strict';
    const labels = {
        zh: {
            title: '代码编辑器', open: '展开代码编辑器', close: '收起编辑器', file: '草稿',
            scratch: '自由草稿', mode: '运行模式', program: '完整程序', snippet: '表达式片段',
            source: 'Cel 源代码', run: '运行代码', running: '运行中…', output: '运行结果',
            idle: '运行当前代码后，结果会显示在这里。', result: '返回值', stdout: '标准输出',
            errors: '诊断', done: '完成', failed: '运行失败', earlier: '上一次运行的结果，代码已修改',
            offline: '无法连接运行服务，请稍后重试。', tooLong: '代码超过 32 KiB 上限。',
            busy: '运行服务正忙，请稍后重试。', timeout: '运行超时。', empty: '先输入要运行的代码。',
            noReport: '运行服务未返回可读结果。', download: '下载 main.cer', onlineRun: '在线运行', localInstructions: '本机运行说明'
        },
        en: {
            title: 'Code editor', open: 'Open code editor', close: 'Collapse editor', file: 'Draft',
            scratch: 'Scratchpad', mode: 'Run mode', program: 'Program', snippet: 'Expression',
            source: 'Cel source code', run: 'Run code', running: 'Running…', output: 'Output',
            idle: 'Run the code to see the result here.', result: 'Return value', stdout: 'Standard output',
            errors: 'Diagnostics', done: 'Completed', failed: 'Run failed', earlier: 'Previous run · source has changed',
            offline: 'Could not connect to the runner. Try again shortly.', tooLong: 'Source exceeds the 32 KiB limit.',
            busy: 'The runner is busy. Please try again.', timeout: 'The run timed out.', empty: 'Enter code to run.',
            noReport: 'The runner did not return a readable report.', download: 'Download main.cer', onlineRun: 'Run online', localInstructions: 'Local run instructions'
        }
    };
    const initialCode = 'main(): i64 ->\n    io:println("Hello, Cel!"),\n    21 * 2.\n';
    const storageKey = 'cel.website.editor.v1';
    const isMode = (mode) => mode === 'program' || mode === 'snippet';
    let language = location.hash.startsWith('#/en') ? 'en' : 'zh';
    const state = { active: 'scratch', open: false, drafts: Object.create(null) };
    try {
        const saved = JSON.parse(localStorage.getItem(storageKey) || 'null');
        if (saved && saved.drafts && typeof saved.drafts === 'object') {
            state.open = saved.open === true;
            for (const [id, draft] of Object.entries(saved.drafts)) {
                if (typeof draft?.source === 'string' && isMode(draft.mode))
                    state.drafts[id] = draft;
            }
            if (saved.active && Object.hasOwn(state.drafts, saved.active))
                state.active = saved.active;
        }
    }
    catch { }
    state.drafts.scratch ||= { source: initialCode, mode: 'program' };
    const pending = new Set();
    let timer;
    let opener = null;
    let css = document.querySelector('link[data-ce-style]');
    if (!css) {
        css = document.createElement('link');
        css.rel = 'stylesheet';
        css.href = '/editor.css';
        css.dataset.ceStyle = 'true';
        document.head.append(css);
    }
    const root = document.getElementById('cel-editor') || document.body.appendChild(document.createElement('div'));
    root.id = 'cel-editor';
    root.innerHTML = `
    <button class="ce-edge" type="button" aria-controls="ce-drawer"><span aria-hidden="true">‹/›</span><span data-label="title"></span></button>
    <div class="ce-backdrop" aria-hidden="true" hidden></div>
    <aside id="ce-drawer" aria-labelledby="ce-heading" hidden>
      <header class="ce-head"><h2 id="ce-heading" data-label="title"></h2><button type="button" class="ce-hide" data-aria="close" data-title="close"><svg aria-hidden="true" width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M6 3l5 5-5 5"/></svg></button></header>
      <div class="ce-controls">
        <label><span data-label="file"></span><select id="ce-files"></select></label>
        <label><span data-label="mode"></span><select id="ce-mode"><option value="program" data-label="program"></option><option value="snippet" data-label="snippet"></option></select></label>
      </div>
      <div class="ce-example-note" hidden></div>
      <div class="ce-code"><pre aria-hidden="true" class="ce-lines"></pre><textarea id="ce-source" wrap="off" spellcheck="false" autocapitalize="off" autocomplete="off" data-aria="source"></textarea></div>
      <div class="ce-runbar"><button type="button" id="ce-run"><span aria-hidden="true">▶</span> <span></span></button><kbd></kbd><button type="button" class="ce-download" data-label="download" hidden></button></div>
      <section class="ce-output" aria-labelledby="ce-output-title"><div class="ce-output-head"><h3 id="ce-output-title" data-label="output"></h3><span class="ce-status" role="status"></span></div><div class="ce-report" tabindex="0" role="region" aria-labelledby="ce-output-title"></div></section>
    </aside>`;
    const el = (selector) => root.querySelector(selector);
    const source = el('#ce-source');
    const files = el('#ce-files');
    const modeSelect = el('#ce-mode');
    const run = el('#ce-run');
    const edge = el('.ce-edge');
    const drawer = el('#ce-drawer');
    const closeButton = el('.ce-hide');
    const backdrop = el('.ce-backdrop');
    const shell = document.getElementById('site-shell');
    const overlay = matchMedia('(max-width: 1099px)');
    const draft = () => state.drafts[state.active];
    const t = (key) => labels[language][key];
    function save() {
        clearTimeout(timer);
        try {
            localStorage.setItem(storageKey, JSON.stringify(state));
        }
        catch { }
    }
    function lineNumbers() {
        const lines = el('.ce-lines');
        lines.textContent = Array.from({ length: source.value.split('\n').length }, (_, i) => i + 1).join('\n');
        lines.scrollTop = source.scrollTop;
    }
    const intTypes = new Set(['i8', 'i16', 'i32', 'i64', 'i128', 'u8', 'u16', 'u32', 'u64', 'u128']);
    const floatTypes = new Set(['f32', 'f64']);
    const isRecord = (v) => typeof v === 'object' && v !== null && !Array.isArray(v);
    function quoteSingle(text) {
        return "'" + text
            .replace(/\\/g, '\\\\')
            .replace(/'/g, "\\'")
            .replace(/\n/g, '\\n')
            .replace(/\r/g, '\\r')
            .replace(/\t/g, '\\t')
            .replace(/\0/g, '\\0') + "'";
    }
    function formatBinaryHex(hex) {
        if (!hex || hex.length % 2 !== 0)
            return '<<>>';
        const bytes = [];
        for (let i = 0; i < hex.length; i += 2) {
            const byte = parseInt(hex.slice(i, i + 2), 16);
            if (Number.isNaN(byte))
                return '<<>>';
            bytes.push(byte);
        }
        return '<<' + bytes.join(', ') + '>>';
    }
    function splitTopLevel(text, sep) {
        const parts = [];
        let angle = 0;
        let brace = 0;
        let start = 0;
        for (let i = 0; i < text.length; i++) {
            const ch = text[i];
            if (ch === '<')
                angle++;
            else if (ch === '>')
                angle = Math.max(0, angle - 1);
            else if (ch === '{')
                brace++;
            else if (ch === '}')
                brace = Math.max(0, brace - 1);
            else if (ch === sep && angle === 0 && brace === 0) {
                parts.push(text.slice(start, i).trim());
                start = i + 1;
            }
        }
        const tail = text.slice(start).trim();
        if (tail || parts.length > 0)
            parts.push(tail);
        return parts;
    }
    function genericArgs(typeName, prefix) {
        return typeName.startsWith(prefix + '<') && typeName.endsWith('>')
            ? typeName.slice(prefix.length + 1, -1).trim()
            : null;
    }
    function isMapEntry(v) {
        if (!isRecord(v))
            return false;
        const keys = Object.keys(v);
        return keys.length === 2 && 'key' in v && 'value' in v;
    }
    function formatTerm(value) {
        if (!isRecord(value) || typeof value.variant !== 'string')
            return null;
        const v = value.value;
        switch (value.variant) {
            case 'Nil': return 'nil';
            case 'Bool': return typeof v === 'boolean' ? (v ? 'true' : 'false') : null;
            case 'Int':
            case 'I8':
            case 'I16':
            case 'I32':
            case 'UInt':
            case 'U8':
            case 'U16':
            case 'U32':
            case 'I128':
            case 'U128':
            case 'Float':
            case 'F32':
                return typeof v === 'string' || typeof v === 'number' ? String(v) : null;
            case 'Atom': return formatCelValue(v, 'atom');
            case 'Str': return formatCelValue(v, 'String');
            case 'Bin': return formatCelValue(v, 'Binary');
            case 'Char': return formatCelValue(v, 'char');
            case 'List': return Array.isArray(v) ? '[' + v.map(item => formatCelValue(item, 'Term')).join(', ') + ']' : null;
            case 'Tuple': return Array.isArray(v) ? '{' + v.map(item => formatCelValue(item, 'Term')).join(', ') + '}' : null;
            case 'Map': return Array.isArray(v) && v.every(isMapEntry)
                ? '#{' + v.map(entry => formatCelValue(entry.key, 'atom') + ' => ' + formatCelValue(entry.value, 'Term')).join(', ') + '}'
                : null;
            default: return null;
        }
    }
    function formatCelValue(value, typeName) {
        const t = (typeName || '').trim();
        if (t === 'void' && value === null)
            return 'void';
        if (t === 'Json')
            return JSON.stringify(value, null, 2);
        if (intTypes.has(t) && (typeof value === 'string' || typeof value === 'number'))
            return String(value);
        if (floatTypes.has(t) && (typeof value === 'number' || typeof value === 'string'))
            return String(value);
        if (t === 'bool' && typeof value === 'boolean')
            return value ? 'true' : 'false';
        if (t === 'String' && typeof value === 'string')
            return JSON.stringify(value);
        if (t === 'char' && typeof value === 'string')
            return 'c' + quoteSingle(value);
        if (t === 'atom' && isRecord(value) && typeof value.atom === 'string')
            return quoteSingle(value.atom);
        if (t === 'Binary' && isRecord(value) && value.encoding === 'hex' && typeof value.data === 'string') {
            return formatBinaryHex(value.data);
        }
        const mapInner = genericArgs(t, 'Map');
        if (mapInner !== null && Array.isArray(value) && value.every(isMapEntry)) {
            const [keyType, valType] = splitTopLevel(mapInner, ',');
            return '#{' + value.map(entry => formatCelValue(entry.key, keyType) + ' => ' + formatCelValue(entry.value, valType)).join(', ') + '}';
        }
        const seqInner = genericArgs(t, 'Vec') ?? genericArgs(t, 'Slice')
            ?? (() => { const a = genericArgs(t, 'Array'); return a !== null ? splitTopLevel(a, ';')[0] : null; })();
        if (seqInner !== null && Array.isArray(value)) {
            return '[' + value.map(item => formatCelValue(item, seqInner)).join(', ') + ']';
        }
        if (t.startsWith('{') && t.endsWith('}') && Array.isArray(value)) {
            const fieldTypes = splitTopLevel(t.slice(1, -1), ',');
            return '{' + value.map((item, i) => formatCelValue(item, fieldTypes[i])).join(', ') + '}';
        }
        const optInner = genericArgs(t, 'Option');
        if (optInner !== null && isRecord(value)) {
            if (value.variant === 'None')
                return 'None';
            if (value.variant === 'Some')
                return 'Some(' + formatCelValue(value.value, optInner) + ')';
        }
        const resInner = genericArgs(t, 'Result');
        if (resInner !== null && isRecord(value)) {
            const [okType, errType] = splitTopLevel(resInner, ',');
            if (value.variant === 'Ok')
                return 'Ok(' + formatCelValue(value.value, okType) + ')';
            if (value.variant === 'Err')
                return 'Err(' + formatCelValue(value.value, errType) + ')';
        }
        const listMatch = /(?:^|::)List<(.+)>$/.exec(t);
        if (listMatch && isRecord(value) && (value.variant === 'Nil' || value.variant === 'Cons')) {
            const elemType = listMatch[1].trim();
            const items = [];
            let cur = value;
            let valid = true;
            while (isRecord(cur) && cur.variant === 'Cons') {
                if (!isRecord(cur.value) || !('head' in cur.value) || !('tail' in cur.value)) {
                    valid = false;
                    break;
                }
                items.push(formatCelValue(cur.value.head, elemType));
                cur = cur.value.tail;
            }
            if (valid && isRecord(cur) && cur.variant === 'Nil')
                return '[' + items.join(', ') + ']';
        }
        if (t === 'Term' || t.endsWith('::Term')) {
            const rendered = formatTerm(value);
            if (rendered !== null)
                return rendered;
        }
        if (value === null)
            return 'null';
        if (typeof value === 'boolean')
            return value ? 'true' : 'false';
        if (typeof value === 'number')
            return String(value);
        if (typeof value === 'string')
            return value === '<function>' ? value : JSON.stringify(value);
        if (Array.isArray(value)) {
            if (value.length > 0 && value.every(isMapEntry)) {
                return '#{' + value.map(entry => formatCelValue(entry.key) + ' => ' + formatCelValue(entry.value)).join(', ') + '}';
            }
            return '[' + value.map(item => formatCelValue(item)).join(', ') + ']';
        }
        if (isRecord(value)) {
            const keys = Object.keys(value);
            if (keys.length === 1 && typeof value.atom === 'string')
                return quoteSingle(value.atom);
            if (keys.length === 2 && value.encoding === 'hex' && typeof value.data === 'string')
                return formatBinaryHex(value.data);
            if (keys.length === 1 && 'Owned' in value)
                return formatCelValue(value.Owned);
            if (typeof value.variant === 'string' && keys.every(k => k === 'variant' || k === 'value')) {
                return 'value' in value ? value.variant + '(' + formatCelValue(value.value) + ')' : value.variant;
            }
        }
        return JSON.stringify(value, null, 2);
    }
    function section(parent, title, value) {
        const heading = document.createElement('h4');
        heading.textContent = title;
        const pre = document.createElement('pre');
        pre.textContent = value;
        parent.append(heading, pre);
    }
    function displayReport() {
        const report = draft().report;
        const busy = pending.has(state.active);
        const box = el('.ce-report');
        const status = el('.ce-status');
        box.replaceChildren();
        status.textContent = busy ? t('running') : report ? t(report.ok ? 'done' : 'failed') : '';
        status.dataset.state = busy ? 'busy' : report?.ok ? 'done' : report ? 'error' : '';
        box.setAttribute('aria-busy', String(busy));
        run.disabled = busy;
        run.lastElementChild.textContent = t(busy ? 'running' : draft().environment === 'local' ? 'onlineRun' : 'run');
        if (!report) {
            box.textContent = busy ? '' : t('idle');
            return;
        }
        if (draft().changed) {
            const note = document.createElement('p');
            note.className = 'ce-stale';
            note.textContent = t('earlier');
            box.append(note);
        }
        if (report.stdout)
            section(box, t('stdout'), report.stdout);
        if (report.result) {
            const { type, value, display } = report.result;
            const shown = typeof display === 'string' ? display : formatCelValue(value, type);
            section(box, t('result') + (type ? ' · ' + type : ''), shown ?? type ?? '');
        }
        if (!report.ok) {
            const message = report.localError ? t(report.localError) : report.diagnostics?.map(item => {
                const at = item.location;
                const position = at?.line ? ' (' + at.line + ':' + at.column + ')' : '';
                return [item.code, item.message].filter(Boolean).join(' · ') + position;
            }).join('\n') || t('noReport');
            section(box, t('errors'), message);
        }
    }
    function syncDrawer() {
        const modal = state.open && overlay.matches;
        drawer.hidden = !state.open;
        edge.hidden = state.open;
        backdrop.hidden = !modal;
        shell.inert = modal;
        if (modal) {
            drawer.setAttribute('role', 'dialog');
            drawer.setAttribute('aria-modal', 'true');
            if (!drawer.contains(document.activeElement))
                closeButton.focus({ preventScroll: true });
        }
        else {
            drawer.removeAttribute('role');
            drawer.removeAttribute('aria-modal');
        }
        document.body.classList.toggle('cel-editor-visible', state.open);
        document.body.classList.toggle('ce-modal-open', modal);
    }
    function render() {
        root.querySelectorAll('[data-label]').forEach(node => { node.textContent = t(node.dataset.label); });
        root.querySelectorAll('[data-aria]').forEach(node => { node.setAttribute('aria-label', t(node.dataset.aria)); });
        root.querySelectorAll('[data-title]').forEach(node => { node.title = t(node.dataset.title); });
        edge.setAttribute('aria-label', t('open'));
        edge.setAttribute('aria-expanded', String(state.open));
        syncDrawer();
        files.replaceChildren();
        for (const [id, item] of Object.entries(state.drafts)) {
            const title = id === 'scratch' ? t('scratch') : item.titles?.[language] || item.filename || 'main.cer';
            files.add(new Option(title, id));
        }
        files.value = state.active;
        modeSelect.value = draft().mode;
        const note = el('.ce-example-note');
        const localHint = language === 'zh' ? '此示例需要本机环境。' : 'This example needs a local environment.';
        const local = draft().environment === 'local';
        const message = draft().note?.[language] || (local ? localHint : '');
        const showInstructions = note.dataset.draft === state.active && note.querySelector('details')?.open;
        note.dataset.draft = state.active;
        note.replaceChildren();
        if (local && message !== localHint) {
            const details = document.createElement('details');
            details.open = Boolean(showInstructions);
            const summary = document.createElement('summary');
            summary.textContent = t('localInstructions');
            const instructions = document.createElement('p');
            instructions.textContent = message;
            details.append(summary, instructions);
            note.append(details);
        }
        else
            note.textContent = message;
        drawer.classList.toggle('ce-local', local);
        el('.ce-download').hidden = !local;
        note.hidden = !message;
        if (source.value !== draft().source)
            source.value = draft().source;
        lineNumbers();
        el('kbd').textContent = /Mac|iPhone|iPad/.test(navigator.platform) ? '⌘ ↵' : 'Ctrl ↵';
        displayReport();
    }
    async function execute() {
        const id = state.active;
        const item = draft();
        if (pending.has(id))
            return;
        const submitted = { source: item.source, mode: item.mode };
        const localError = !item.source.trim() ? 'empty' : new Blob([item.source]).size > 32768 ? 'tooLong' : '';
        if (localError) {
            item.report = { ok: false, localError };
            item.changed = false;
            displayReport();
            save();
            return;
        }
        pending.add(id);
        displayReport();
        const abort = new AbortController();
        const timeout = setTimeout(() => abort.abort(), 9000);
        try {
            const endpoint = (typeof window.CEL_RUNNER_URL === 'string' && window.CEL_RUNNER_URL.trim())
                || document.querySelector('meta[name="cel-runner-url"]')?.content.trim()
                || '/api/run';
            const response = await fetch(endpoint, {
                method: 'POST', mode: 'cors', credentials: 'omit',
                headers: { 'Content-Type': 'application/json' },
                body: JSON.stringify(submitted), signal: abort.signal
            });
            if (response.status === 429)
                item.report = { ok: false, localError: 'busy' };
            else if (response.status === 503 || response.status === 502)
                item.report = { ok: false, localError: 'offline' };
            else {
                const result = await response.json();
                item.report = typeof result?.ok === 'boolean' ? result : { ok: false, localError: 'noReport' };
            }
        }
        catch (err) {
            item.report = { ok: false, localError: err instanceof Error && err.name === 'AbortError' ? 'timeout' : 'offline' };
        }
        finally {
            clearTimeout(timeout);
            pending.delete(id);
            item.changed = item.source !== submitted.source || item.mode !== submitted.mode;
            if (state.active === id)
                displayReport();
            save();
        }
    }
    function fingerprint(value) {
        let hash = 2166136261;
        for (let i = 0; i < value.length; i++)
            hash = Math.imul(hash ^ value.charCodeAt(i), 16777619);
        return (hash >>> 0).toString(36);
    }
    function open(code, options = {}) {
        if (!state.open)
            opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
        if (typeof code === 'string') {
            const mode = isMode(options.mode) ? options.mode : 'program';
            const id = 'example-' + (options.id || fingerprint(mode + code));
            if (!state.drafts[id])
                state.drafts[id] = { source: code, mode, titles: {}, filename: options.filename || (mode === 'snippet' ? 'eval.cer' : 'main.cer') };
            const example = state.drafts[id];
            if (!pending.has(id) && example.mode === mode && options.previousDefault === fingerprint(example.source)) {
                example.source = code;
                example.changed = Boolean(example.report);
            }
            example.environment = options.environment;
            example.note = options.note;
            example.titles ||= {};
            if (options.title)
                example.titles[language] = options.title;
            if (options.titles)
                Object.assign(example.titles, options.titles);
            state.active = id;
        }
        state.open = true;
        render();
        save();
        (overlay.matches ? closeButton : source).focus({ preventScroll: true });
    }
    function close() {
        state.open = false;
        render();
        save();
        (opener?.isConnected && opener !== document.body ? opener : edge).focus({ preventScroll: true });
    }
    edge.addEventListener('click', () => open());
    closeButton.addEventListener('click', close);
    backdrop.addEventListener('click', close);
    overlay.addEventListener('change', syncDrawer);
    const viewport = window.visualViewport;
    function fitKeyboard() {
        if (viewport && overlay.matches && viewport.scale === 1)
            drawer.style.setProperty('--ce-height', viewport.height + 'px');
        else
            drawer.style.removeProperty('--ce-height');
    }
    viewport?.addEventListener('resize', fitKeyboard);
    fitKeyboard();
    files.addEventListener('change', () => { state.active = files.value; render(); save(); });
    modeSelect.addEventListener('change', () => {
        if (!isMode(modeSelect.value))
            return;
        draft().mode = modeSelect.value;
        draft().changed = true;
        displayReport();
        save();
    });
    source.addEventListener('input', () => {
        draft().source = source.value;
        if (!draft().changed && draft().report) {
            draft().changed = true;
            displayReport();
        }
        lineNumbers();
        clearTimeout(timer);
        timer = setTimeout(save, 200);
    });
    source.addEventListener('scroll', () => { el('.ce-lines').scrollTop = source.scrollTop; });
    window.addEventListener('pagehide', save);
    document.addEventListener('keydown', event => {
        if (!state.open || event.isComposing)
            return;
        if (event.key === 'Escape' && (overlay.matches || drawer.contains(document.activeElement))) {
            event.preventDefault();
            close();
            return;
        }
        if (event.key === 'Tab' && overlay.matches) {
            const last = el('.ce-report');
            if (event.shiftKey && document.activeElement === closeButton) {
                event.preventDefault();
                last.focus();
            }
            else if (!event.shiftKey && document.activeElement === last) {
                event.preventDefault();
                closeButton.focus();
            }
        }
        if (event.key === 'Enter' && (event.ctrlKey || event.metaKey) && drawer.contains(document.activeElement)) {
            event.preventDefault();
            execute();
        }
    });
    run.addEventListener('click', execute);
    el('.ce-download').addEventListener('click', () => {
        const link = document.createElement('a');
        const url = URL.createObjectURL(new Blob([draft().source], { type: 'text/plain;charset=utf-8' }));
        link.href = url;
        link.download = 'main.cer';
        root.append(link);
        link.click();
        link.remove();
        setTimeout(() => URL.revokeObjectURL(url), 1000);
    });
    window.CelEditor = { open, setLanguage(lang) { language = lang === 'en' ? 'en' : 'zh'; render(); } };
    render();
})();
