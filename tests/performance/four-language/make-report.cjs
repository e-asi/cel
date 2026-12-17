// Regenerate report.html from benchmark runs with explicit interpreter / JIT / AOT columns.
//   node make-report.cjs [--interp <dir>] [--jit <dir>] [--before <dir>] [--after <dir>]
// Reads ../../../target/<interp>/comparison.csv (interpreter, metered)
// and  ../../../target/<jit>/comparison.csv    (JIT + AOT, optional).
// Directory names are relative to target/; defaults keep backward compatibility.
const fs = require('fs');
const path = require('path');

const root = path.resolve(__dirname, '..', '..', '..');
const target = path.join(root, 'target');
function option(flags, fallback) {
    for (const flag of flags) {
        const index = process.argv.indexOf(flag);
        if (index < 0) continue;
        const value = process.argv[index + 1];
        if (!value || value.startsWith('--')) throw new Error(`${flag} needs a directory name`);
        return value;
    }
    return fallback;
}
const interpDir = option(['--interp', '--before'], 'roadmap-interpreter-2026-11-23-before');
const jitDir = option(['--jit', '--after'], 'jit-observability-final');
const resolveDir = d => path.isAbsolute(d) ? d : path.join(target, d);
const interpPath = path.join(resolveDir(interpDir), 'comparison.csv');
const jitPath = path.join(resolveDir(jitDir), 'comparison.csv');
const outArg = option(['--out'], null);
const defaultOutDir = fs.existsSync(resolveDir(jitDir)) ? resolveDir(jitDir) : resolveDir(interpDir);
const outPath = outArg ? path.resolve(outArg) : path.join(defaultOutDir, 'report.html');

function readCsv(file) {
    const text = fs.readFileSync(file, 'utf8').trim().split(/\r?\n/);
    const head = text[0].split(',').map(s => s.replace(/^"|"$/g, ''));
    return text.slice(1).map(line => {
        const cells = line.split(',').map(s => s.replace(/^"|"$/g, ''));
        return Object.fromEntries(head.map((k, i) => [k, cells[i]]));
    });
}
function countTimedSamples(dir) {
    const file = path.join(resolveDir(dir), 'samples.csv');
    if (!fs.existsSync(file)) return null;
    const rows = readCsv(file);
    return {
        total: rows.length,
        timed: rows.filter(r => r.warmup !== 'true').length,
    };
}
const num = v => (v === undefined || v === null || v === '' ? null : Number(v));

const interpRows = fs.existsSync(interpPath) ? readCsv(interpPath) : [];
const jitRows = fs.existsSync(jitPath) ? readCsv(jitPath) : [];
if (!interpRows.length && !jitRows.length) {
    throw new Error(`No comparison.csv found in ${interpDir} or ${jitDir}`);
}

const interpMap = new Map(interpRows.map(r => [r.case + '/' + r.size, r]));
const jitMap = new Map(jitRows.map(r => [r.case + '/' + r.size, r]));
const keys = [...new Set([...interpMap.keys(), ...jitMap.keys()])];

const rows = keys.map(key => {
    const ir = interpMap.get(key) || null;
    const jr = jitMap.get(key) || null;
    const base = ir || jr;
    const isProcess = base.profile !== 'kernel';
    const interpBackend = ir ? (ir.cel_backend || (isProcess ? 'cli-interpreter' : 'interpreter')) : null;
    const interpMetered = ir ? (ir.cel_metered || 'yes') : null;
    const jitBackend = jr ? (jr.cel_backend || (isProcess ? 'cli-interpreter' : 'jit')) : null;
    const jitMetered = jr ? (jr.cel_metered || (isProcess ? 'yes' : 'no')) : null;
    const aotUs = num(ir?.cel_native_us) ?? num(jr?.cel_native_us);
    return {
        c: base.case,
        s: Number(base.size),
        u: base.unit,
        p: base.profile,
        cmp: base.comparability || null,
        vals: {
            interp: num(ir?.cel_us),
            jit: base.profile === 'kernel' ? num(jr?.cel_us) : null,
            aot: aotUs,
            rust: num(ir?.rust_us) ?? num(jr?.rust_us),
            erlang: num(ir?.erlang_us) ?? num(jr?.erlang_us),
            cpp: num(ir?.cpp_us) ?? num(jr?.cpp_us),
            go: num(ir?.go_us) ?? num(jr?.go_us),
        },
        meta: {
            interp_backend: interpBackend,
            interp_metered: interpMetered,
            jit_backend: base.profile === 'kernel' ? jitBackend : null,
            jit_metered: base.profile === 'kernel' ? jitMetered : null,
            aot_metered: aotUs != null ? 'no' : null,
        }
    };
});

// Rank the three size tiers inside each kernel case; process cases have one.
const tiers = new Map();
for (const r of rows) {
    if (r.p !== 'kernel') continue;
    if (!tiers.has(r.c)) tiers.set(r.c, []);
    tiers.get(r.c).push(r.s);
}
for (const list of tiers.values()) list.sort((x, y) => x - y);
for (const r of rows) {
    r.t = r.p === 'kernel' ? tiers.get(r.c).indexOf(r.s) : -1;
}

const interpSamples = countTimedSamples(interpDir);
const jitSamples = countTimedSamples(jitDir);
const data = {
    rows,
    source: { interp: interpDir, jit: jitDir },
    samples: {
        interp: interpSamples,
        jit: jitSamples,
    },
    hasGo: rows.some(r => r.vals.go != null),
    columns: rows.some(r => r.vals.go != null) ? 7 : 6
};

const template = `<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>cel 多语言与分后端性能对比</title>
<style>
:root{--bg:#ffffff;--fg:#1c1c1e;--muted:#6b6b70;--line:rgba(0,0,0,.10);--surface:#f6f6f4;--card:#ffffff;--good:#0F6E56;--bad:#A32D2D;--accent:#534AB7;--warn:#9A6700}
@media (prefers-color-scheme:dark){:root{--bg:#17171b;--fg:#e9e9e6;--muted:#a2a29c;--line:rgba(255,255,255,.13);--surface:#222228;--card:#1d1d23;--good:#5DCAA5;--bad:#F09595;--accent:#AFA9EC;--warn:#E3B341}}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--fg);font-family:-apple-system,BlinkMacSystemFont,"Segoe UI","PingFang SC","Microsoft YaHei",sans-serif;font-size:13px;line-height:1.6}
.wrap{max-width:1360px;margin:0 auto;padding:32px 24px 64px}
h1{font-size:22px;font-weight:600;margin:0 0 6px}
h2{font-size:15px;font-weight:600;margin:0}
.sub{color:var(--muted);margin:0 0 24px;font-size:13px}
.cards{display:grid;grid-template-columns:repeat(auto-fit,minmax(200px,1fr));gap:12px;margin-bottom:28px}
.card{background:var(--surface);border-radius:12px;padding:16px 18px}
.card .k{color:var(--muted);font-size:12px}
.card .v{font-size:24px;font-weight:600;line-height:1.3;margin-top:4px}
.card .n{color:var(--muted);font-size:11px;margin-top:2px}
section{margin-bottom:32px}
.sechead{display:flex;align-items:baseline;gap:12px;flex-wrap:wrap;margin-bottom:12px}
.hint{color:var(--muted);font-size:12px}
.controls{display:flex;gap:18px;flex-wrap:wrap;margin-bottom:12px;align-items:center}
.cgroup{display:flex;align-items:center;gap:6px}
.cgroup>span{color:var(--muted);font-size:12px;margin-right:2px}
button{font:inherit;font-size:12px;color:var(--fg);background:transparent;border:1px solid var(--line);border-radius:7px;padding:5px 10px;cursor:pointer}
button:hover{border-color:var(--accent)}
button.on{background:var(--accent);border-color:var(--accent);color:#fff}
.tablewrap{overflow-x:auto;border:1px solid var(--line);border-radius:12px}
table{border-collapse:collapse;width:100%;min-width:1120px}
thead th{position:sticky;top:0;background:var(--surface);font-weight:600;font-size:12px;text-align:right;padding:10px 10px;border-bottom:1px solid var(--line);white-space:nowrap;z-index:2}
thead th:first-child,thead th:nth-child(2),thead th:last-child{text-align:left}
tbody tr:hover{background:var(--surface)}
tbody td{padding:7px 10px;border-bottom:1px solid var(--line);vertical-align:middle}
tbody tr:last-child td{border-bottom:none}
.name{white-space:nowrap;font-size:12px}
.tag{color:var(--muted);font-size:10px;margin-left:6px;border:1px solid var(--line);border-radius:4px;padding:0 4px}
.size{white-space:nowrap;font-variant-numeric:tabular-nums;font-size:12px}
.unit{color:var(--muted);font-size:10px;margin-left:6px}
.cell{min-width:104px;text-align:right}
.barbox{position:relative;height:20px;display:flex;align-items:center;justify-content:flex-end}
.bar{position:absolute;left:0;top:5px;height:10px;border-radius:2px;opacity:.26}
.num{position:relative;font-variant-numeric:tabular-nums;font-size:12px}
.meta{font-size:11px;white-space:nowrap}
.pill{display:inline-block;font-size:10px;line-height:1.4;padding:1px 5px;border-radius:4px;margin-right:4px;border:1px solid var(--line)}
.pill.metered{color:var(--good);border-color:rgba(29,158,117,.35);background:rgba(29,158,117,.08)}
.pill.unmetered{color:var(--warn);border-color:rgba(154,103,0,.35);background:rgba(154,103,0,.08)}
.pill.fallback{color:var(--bad);border-color:rgba(226,75,74,.35);background:rgba(226,75,74,.08)}
.ratio{font-variant-numeric:tabular-nums;font-size:12px;font-weight:600;text-align:right;white-space:nowrap}
.ratio.ok{color:var(--good)}
.ratio.over{color:var(--bad)}
.empty{color:var(--muted)}
footer{color:var(--muted);font-size:12px;border-top:1px solid var(--line);padding-top:16px}
footer p{margin:4px 0}
</style>
</head>
<body>
<div class="wrap">
<h1>cel 多语言与分后端性能对比</h1>
<p class="sub" id="sub">显式分列 <code>cel 解释器（已计量）</code>、<code>cel JIT 原型（未计量）</code>、<code>cel AOT（本机码）</code>，与 Rust / Erlang / C++ 对照（单位 µs，越低越好）</p>
<div class="cards" id="cards"></div>
<section>
 <div class="sechead"><h2>分后端明细表</h2><span class="hint">单列标明实际执行后端、是否命中/回退及 fuel 计量状态</span></div>
 <div class="controls" id="controls"></div>
 <div class="tablewrap"><table id="grid"></table></div>
</section>
<footer id="footer"></footer>
</div>
<script>
/*__DATA__*/
var COLS=[
 {k:'interp',n:'cel 解释器',c:'#7F77DD'},
 {k:'jit',n:'cel JIT 原型',c:'#C77DFF'},
 {k:'aot',n:'cel AOT',c:'#1D9E75'},
 {k:'rust',n:'Rust',c:'#D85A30'},
 {k:'erlang',n:'Erlang',c:'#D4537E'},
 {k:'cpp',n:'C++',c:'#378ADD'}
].concat(DATA.hasGo?[{k:'go',n:'Go',c:'#00ADD8'}]:[]);
if(DATA.hasGo){var subEl=document.getElementById('sub');if(subEl)subEl.innerHTML='显式分列 <code>cel 解释器（已计量）</code>、<code>cel JIT 原型（未计量）</code>、<code>cel AOT（本机码）</code>，与 Rust / Erlang / C++ / Go 对照（单位 µs，越低越好）';}
var state={tier:'large',sort:'case'};
function fmt(v){if(v==null)return '—';if(v>=1000)return Math.round(v).toLocaleString('en-US');if(v>=10)return v.toFixed(1);return v.toFixed(2);}
function eligible(r){if(state.tier==='all')return true;if(r.p!=='kernel')return true;var want=state.tier==='small'?0:state.tier==='mid'?1:2;return r.t===want;}
function ratio(r){var v=r.vals.interp,e=r.vals.erlang;return (v!=null&&e!=null&&e>0)?v/e:null;}

function renderCards(){
 var is=DATA.samples.interp, js=DATA.samples.jit;
 var kernels=DATA.rows.filter(function(r){return r.p==='kernel'&&r.t===2;});
 var ratios=kernels.map(ratio).filter(function(x){return x!=null;});
 var medRatio=ratios.length?ratios.slice().sort(function(a,b){return a-b;})[Math.floor(ratios.length/2)]:null;
 var html=[
  '<div class="card"><div class="k">解释器数据样本</div><div class="v">'+(is?is.timed.toLocaleString('en-US'):'—')+'</div><div class="n">计时样本（总 '+(is?is.total.toLocaleString('en-US'):'—')+'），来源 '+DATA.source.interp+'</div></div>',
  '<div class="card"><div class="k">JIT 原型数据样本</div><div class="v">'+(js?js.timed.toLocaleString('en-US'):'—')+'</div><div class="n">计时样本（总 '+(js?js.total.toLocaleString('en-US'):'—')+'），来源 '+DATA.source.jit+'</div></div>',
  '<div class="card"><div class="k">大档解释器 / Erlang 中位比</div><div class="v">'+(medRatio!=null?medRatio.toFixed(1)+'×':'—')+'</div><div class="n">严格关闭 JIT，含逐操作 fuel 计量</div></div>',
  '<div class="card"><div class="k">后端分列</div><div class="v">3 + '+(DATA.hasGo?4:3)+'</div><div class="n">解释器 / JIT / AOT 独立列 + '+(DATA.hasGo?'Rust/Erlang/C++/Go':'Rust/Erlang/C++')+'</div></div>'
 ].join('');
 document.getElementById('cards').innerHTML=html;
}

function makeControls(){
 var groups=[
  ['tier',[['small','小'],['mid','中'],['large','大'],['all','全部']],'规模档位'],
  ['sort',[['case','场景名'],['interp','解释器耗时'],['ratio','解释器/Erlang']],'排序']
 ];
 document.getElementById('controls').innerHTML=groups.map(function(g){
  return '<div class="cgroup"><span>'+g[2]+'</span>'+g[1].map(function(o){
   return '<button data-k="'+g[0]+'" data-v="'+o[0]+'" class="'+(state[g[0]]===o[0]?'on':'')+'">'+o[1]+'</button>';
  }).join('')+'</div>';
 }).join('');
 document.getElementById('controls').addEventListener('click',function(e){
  var b=e.target.closest('button');if(!b)return;
  state[b.dataset.k]=b.dataset.v;makeControls();renderGrid();
 });
}

function backendBadges(r){
 var m=r.meta, out=[];
 if(m.interp_backend){
  var mc=m.interp_metered==='yes'?'metered':'unmetered';
  out.push('<span class="pill '+mc+'">解释器:'+m.interp_backend+'('+(m.interp_metered==='yes'?'已计量':'未计量')+')</span>');
 }
 if(m.jit_backend){
  var fb=m.jit_backend.indexOf('fallback')>=0;
  var jc=fb?'fallback':(m.jit_metered==='yes'?'metered':'unmetered');
  out.push('<span class="pill '+jc+'">JIT:'+m.jit_backend+'('+(m.jit_metered==='yes'?'已计量':'未计量')+')</span>');
 }
 if(r.vals.aot!=null){
  out.push('<span class="pill unmetered">AOT(未计量)</span>');
 }
 return out.join('');
}

function renderGrid(){
 var list=DATA.rows.filter(eligible);
 list.sort(function(x,y){
  if(state.sort==='interp')return (y.vals.interp||0)-(x.vals.interp||0);
  if(state.sort==='ratio')return (ratio(y)||0)-(ratio(x)||0);
  return x.c.localeCompare(y.c)||x.s-y.s;
 });
 var head='<thead><tr><th>场景</th><th>规模</th>'+COLS.map(function(l){return '<th>'+l.n+'</th>';}).join('')+'<th>解释器/Erlang</th><th>后端与计量</th></tr></thead>';
 var body=list.map(function(r){
  var vals=COLS.map(function(l){return r.vals[l.k];});
  var present=vals.filter(function(v){return v!=null;});
  var max=present.length?Math.max.apply(null,present):1;
  var cells=COLS.map(function(l,i){
   var v=vals[i];
   if(v==null)return '<td class="cell empty">—</td>';
   var w=Math.max(2,Math.log10(v+1)/Math.log10(max+1)*100);
   return '<td class="cell" title="'+l.n+' · '+fmt(v)+' µs"><div class="barbox"><span class="bar" style="width:'+w.toFixed(1)+'%;background:'+l.c+'"></span><span class="num">'+fmt(v)+'</span></div></td>';
  }).join('');
  var q=ratio(r),cls=q==null?'':(q<=1?'ok':'over');
  var qt=q==null?'—':(q>=10?q.toFixed(1):q.toFixed(2))+'×';
  return '<tr><td class="name">'+r.c+'<span class="tag">'+r.p+'</span>'+(r.cmp?'<span class="tag">'+r.cmp+'</span>':'')+'</td><td class="size">'+fmt(r.s)+'<span class="unit">'+r.u+'</span></td>'+cells+'<td class="ratio '+cls+'">'+qt+'</td><td class="meta">'+backendBadges(r)+'</td></tr>';
 }).join('');
 document.getElementById('grid').innerHTML=head+'<tbody>'+body+'</tbody>';
}

document.getElementById('footer').innerHTML=
 '<p>数据来源：解释器 <code>target/'+DATA.source.interp+'/comparison.csv</code>；JIT 原型 <code>target/'+DATA.source.jit+'/comparison.csv</code>。样本数直接从对应 <code>samples.csv</code> 统计，无硬编码展示值。</p>'+
 '<p>环境变量规范：<code>CEL_JIT</code> 与 <code>CEL_JIT_POLL</code> 在缺省、空串、<code>0</code>、<code>off</code>、<code>false</code>、<code>no</code> 时关闭，仅在 <code>1</code>、<code>on</code>、<code>true</code>、<code>yes</code> 时开启，非法值立即报错。</p>'+
 '<p>进程类场景无 JIT / AOT 列（仅覆盖计算内核），表中显示 —。所有数值为中位数，均通过 oracle 校验。</p>';

renderCards();makeControls();renderGrid();
</script>
</body>
</html>
`;

const html = template.replace('/*__DATA__*/', 'var DATA=' + JSON.stringify(data) + ';');
fs.writeFileSync(outPath, html, 'utf8');
console.log('wrote ' + outPath + ' (' + (html.length / 1024).toFixed(1) + ' KiB, ' + rows.length + ' rows, interp_samples=' + JSON.stringify(interpSamples) + ', jit_samples=' + JSON.stringify(jitSamples) + ')');
