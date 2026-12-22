import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import crypto from 'node:crypto';
import {gzipSync} from 'node:zlib';
import {execFileSync} from 'node:child_process';
import {fileURLToPath} from 'node:url';
import assert from 'node:assert/strict';
import {extract,summarize,key,repeat} from './stats.mjs';
const here=path.dirname(fileURLToPath(import.meta.url)),root=path.resolve(here,'../../..');
if(process.argv[2]!=='--matrix'){
    const args=process.argv.slice(2);
    const release=args[0]==='--release';
    if(release)args.shift();
    const [table='set',coresText='1',layout='hot',writes='50']=args;
    const cores=Number(coresText),pct=Number(writes);
    assert(args.length<=4 && ['set','ordered_set','bag','duplicate_bag'].includes(table) &&
        [1,2,4,8].includes(cores) && ['hot','uniform'].includes(layout) && [0,10,50,100].includes(pct),
        'usage: run.mjs [--release] [table [cores [hot|uniform [write_pct]]]]');
    const {cpus}=JSON.parse(fs.readFileSync(path.join(root,'tests/performance/measure/history/2026-12-04/t22-scoped-final/manifest.json')));
    const chosen=cpus.slice(0,cores);
    const sample=JSON.parse(execFileSync('cargo',['run','--quiet','--offline','--locked',...(release?['--release']:[]),'-p','cel-eval',
        '--example','t24_managed_table','--',chosen.join(','),layout,String(pct),'quick',table],
        {cwd:root,env:{...process.env,CEL_EXPERIMENTAL_ACTOR_NATIVE_JIT:'0'},encoding:'utf8',stdio:['ignore','pipe','inherit']}));
    assert.equal(sample.table,table);assert.deepEqual(sample.cpus,chosen);
    const r=extract({...sample,cores,pct},true);
    console.log(JSON.stringify({table,cores,layout,profile:release?'release':'dev',reads:r.reads,writes:r.writes,
        requests:r.reads+r.writes,wall_ms:r.wall_ns/1e6,p99_us:r.p99_ns/1000,verified:r.verified}));
    process.exit(0);
}
process.argv.splice(2,1);
const [build,out]=process.argv.slice(2,4).map(p=>path.resolve(p));
const table=process.argv[4]??'set';
assert(['set','ordered_set','bag','duplicate_bag'].includes(table));
assert(!fs.existsSync(out),'use a new output directory');fs.mkdirSync(out,{recursive:true});
const buildInfo=JSON.parse(fs.readFileSync(path.join(build,'build.json')));
const sha=p=>crypto.createHash('sha256').update(fs.readFileSync(p)).digest('hex');
const env={...process.env,CEL_EXPERIMENTAL_ACTOR_NATIVE_JIT:'0'};
const run=(v,args)=>JSON.parse(execFileSync(path.join(build,v+'.exe'),args,{env,encoding:'utf8',maxBuffer:16<<20,timeout:60000}));
const prior=JSON.parse(fs.readFileSync(path.join(root,'tests/performance/measure/history/2026-12-04/t22-scoped-final/manifest.json')));
const cpus=prior.cpus;assert.equal(os.cpus()[0].model.trim(),prior.cpu);
const topo=run('scoped',['topology']);const cores=new Set();
for(const i of cpus){const c=topo.cpus.find(c=>c.cpu===i);assert(c.eligible&&c.llc===prior.llc);cores.add(c.group+'/'+c.core);}
assert.equal(cores.size,8);assert.deepEqual(run('strong',['topology']).cpus.map(c=>c.core),topo.cpus.map(c=>c.core));
for(const v of ['strong','scoped'])assert.equal(sha(path.join(build,v+'.exe')),buildInfo.binaries[v].sha256);
for(const n of ['measure.rs','point.cer','bag.cer','duplicate_bag.cer','ordered-check.cer','workers.rs','main.rs'])
    assert.equal(sha(path.join(build,'source/tests/performance/managed-table',n)),sha(path.join(here,n)));
const manifest={table,build:buildInfo,started:new Date().toISOString(),cpu:prior.cpu,os:os.version()+' '+os.release(),topology:topo,cpus,
    warmups_ms:[20,20,20,20],window_ms:240,min_requests:10000,initial_pairs:8,extra_pairs:8,repeat_rule:'repeat cells whose initial paired ns/request range crosses 1.05 or P99 ratio range crosses 1.10',
    gates:{single_core_request_ns_lt:80,eight_core_read_ratio_gt:5,ns_per_request_ratio_max:1.05,p99_ratio_max:1.10},native_actor_jit:'0',
    runner_sha256:Object.fromEntries(['run.mjs','stats.mjs','summarize.mjs','by-operation.mjs','build.mjs','point.cer','bag.cer','duplicate_bag.cer','ordered-check.cer','measure.rs','workers.rs','main.rs'].map(n=>[n,sha(path.join(here,n))]))};
const save=()=>fs.writeFileSync(path.join(out,'manifest.json'),JSON.stringify(manifest,null,2)+'\n');
const cases=[];for(const cores of [1,2,4,8])for(const layout of ['hot','uniform'])for(const pct of [0,10,50,100])cases.push({cores,layout,pct});
save();const rows=[],raw=path.join(out,'histograms.ndjson.gz');
function cycle(cells,trial){
    const k=(Math.floor((trial-1)/2)*7)%cells.length;
    const seq=[...cells.slice(k),...cells.slice(0,k)];if(trial%2===0)seq.reverse();
    for(const c of seq){
        const vs=['strong','scoped'];if((trial+cases.findIndex(x=>key(x)===key(c)))%2===0)vs.reverse();
        for(const [position,v] of vs.entries()){
            const chosen=cpus.slice(0,c.cores),sample=run(v,[chosen.join(','),c.layout,String(c.pct),'240',table]);
            assert.equal(sample.table,table);
            assert.deepEqual(sample.cpus,chosen);
            const record={...c,trial,variant:v,position,...sample};rows.push(extract(record));
            fs.appendFileSync(raw,gzipSync(JSON.stringify(record)+'\n'));
        }
    }
    console.log(`Completed trial ${trial}, ${cells.length} paired cells, ${rows.length} samples`);
}
for(let trial=1;trial<=8;trial++)cycle(cases,trial);
manifest.repeat_cells=summarize(rows).filter(repeat).map(s=>s.key);save();
const more=cases.filter(c=>manifest.repeat_cells.includes(key(c)));
if(more.length)for(let trial=9;trial<=16;trial++)cycle(more,trial);
manifest.completed=new Date().toISOString();manifest.samples=rows.length;manifest.histograms_sha256=sha(raw);save();
execFileSync(process.execPath,[path.join(here,'summarize.mjs'),out],{stdio:'inherit'});
execFileSync(process.execPath,[path.join(here,'by-operation.mjs'),out],{stdio:'inherit'});
