// Windows F6 paced service soak. Same HTTP service; no throughput measurement.
const { replaceOnce } = require('./fixture-source.cjs');
const fs=require('fs'),path=require('path'),net=require('net'),http=require('http'),crypto=require('crypto'),assert=require('assert/strict'),{spawn,spawnSync}=require('child_process');
const root=path.resolve(__dirname,'../..'),native=process.argv.includes('--native');
function option(name,fallback,min,max){const at=process.argv.indexOf(name),value=at<0?fallback:Number(process.argv[at+1]);assert(Number.isFinite(value)&&value>=min&&value<=max,name);return value;}
const seconds=option('--seconds',1800,30,86400),warmup=option('--warmup-seconds',120,5,3600),interval=option('--sample-seconds',30,5,600),updates=option('--updates',8,0,32);
const stableSchema=process.argv.includes('--stable-schema'),primeWatch=process.argv.includes('--prime-watch');
const observeMemory=process.argv.includes('--observe-memory'),signer=path.resolve(process.env.CEL_TEST_SIGNER||process.env.CEL_TEST_BINARY||path.join(root,'target/debug/cel.exe'));
const auditNative=process.argv.includes('--audit-native');assert(!auditNative||native,'--audit-native requires --native');
assert(warmup<seconds,'warmup must finish before the soak duration');
const binary=path.resolve(process.env.CEL_TEST_BINARY||path.join(root,'target/debug/cel.exe'));
const work=fs.mkdtempSync(path.join(root,'target',`http-soak-${native?'native':'managed'}-`)),nativeDir=path.join(work,'native'),bundle=path.join(work,'next.arb');
const pause=ms=>new Promise(r=>setTimeout(r,ms)),relative=file=>path.relative(root,file).split(path.sep).join('/');
const limits={privateGrowthBytes:32*1024*1024,privateTailGrowthBytes:8*1024*1024,privateTailSlopeBytesPerMinute:512*1024,handleGrowth:8,threadGrowth:2,maxActors:16};
const workers=2;
const metadata={started:new Date().toISOString(),backend:native?'native':'managed',binary,binarySha256:crypto.createHash('sha256').update(fs.readFileSync(binary)).digest('hex'),workers,seconds,warmupSeconds:warmup,sampleSeconds:interval,updates,stableSchema,primeWatch,observeMemory,auditNative,limits,benchmarks:false,fullTests:false,linux:false,crossMachine:false};
assert.equal(process.platform,'win32');fs.writeFileSync(path.join(work,'run.json'),JSON.stringify(metadata,null,2)+'\n');
fs.mkdirSync(path.join(work,'package/src'),{recursive:true});fs.mkdirSync(path.join(work,'package/metadata'),{recursive:true});
const seed=Buffer.alloc(32,95),key=crypto.createPrivateKey({key:Buffer.concat([Buffer.from('302e020100300506032b657004220420','hex'),seed]),format:'der',type:'pkcs8'});
fs.writeFileSync(path.join(work,'fixture.seed'),seed);fs.writeFileSync(path.join(work,'fixture.pub'),crypto.createPublicKey(key).export({format:'der',type:'spki'}).subarray(-32));
fs.writeFileSync(path.join(work,'package/cel.toml'),'name = "http-soak-fixture"\nversion = "1.0.0"\n');
fs.writeFileSync(path.join(work,'package/metadata/spawn-entries.txt'),'CEL-SOURCE-SPAWN-1\nhttp|src/main.cer|Server|1|Run|io|-\n');
const original=fs.readFileSync(path.join(__dirname,'main.cer'),'utf8');
function source(counter){
 let text=replaceOnce(original, 'requests:u64=0;','requests:u64=0;cache:String="";'+(counter>=2||stableSchema?`published:u64=${Math.max(2,counter)};`:''));
 text=replaceOnce(text, 'state.requests+=1,',`state.requests+=1,
 scratch=str_concat(clone(method),"-scratch"),
 if str_eq(state.cache,"") -> state.cache="created-by-v${counter}" end,
 assert(str_eq(state.cache,"created-by-v1")),
 if str_eq(target,"/__soak_timeout") -> std::time::sleep_ms(4000), return text_response(200,scratch,close); end,
 if str_eq(target,"/__soak_fail") -> assert(false) end,`);
 text=replaceOnce(text, '"ok"=>std::json::boolean(true)',`"ok"=>std::json::boolean(true),"version"=>std::json::unsigned(${counter}),"cache"=>std::json::string(clone(state.cache)),"snapshot"=>std::json::string(scratch)`+(counter>=2||stableSchema?',"migration"=>std::json::unsigned(state.published)':''));
 assert.notEqual(text,original);return text;
}
let child,closed=false,exitCode,stdout='',stderrTail='',events=[],eventNumber=0,sequence=0,lastRecord=null,paused=false,inRound=false,stopping=false,workError,workload;
const samples=[],publications=[],memoryViolations=[];let port,exit,started,baseline;
function memoryCheck(condition,reason){if(!condition){memoryViolations.push({seconds:(Date.now()-started)/1000,reason});if(!observeMemory)assert(condition,reason);}}
const stderrFile=fs.createWriteStream(path.join(work,'stderr.log'));
function check(){if(workError)throw workError;if(closed)throw Error(`service exited ${exitCode}: ${stdout}${stderrTail}`);}
async function until(action,label,milliseconds=60000){const end=Date.now()+milliseconds;for(;;){check();const result=await action();if(result)return result;if(Date.now()>=end)throw Error(label+': '+stderrTail);await pause(25);}}
function event(predicate,after=-1){return events.find(e=>e.observed>after&&predicate(e));}
function request(method,target,body='',expected=200){check();return new Promise((resolve,reject)=>{
 const req=http.request({host:'127.0.0.1',port,path:target,method,agent:false,headers:{Connection:'close','Content-Length':Buffer.byteLength(body)}},res=>{const parts=[];res.on('data',b=>parts.push(b));res.on('error',reject);res.on('end',()=>{const value=Buffer.concat(parts);try{assert.equal(res.statusCode,expected,target+': '+value.toString());resolve(value);}catch(error){reject(error);}});});
 req.setTimeout(12000,()=>req.destroy(Error('HTTP deadline '+target)));req.on('error',reject);req.end(body);
 });}
async function openPort(){const server=net.createServer();await new Promise(r=>server.listen(0,'127.0.0.1',r));const value=server.address().port;await new Promise(r=>server.close(r));return value;}
async function sign(text,counter){
 fs.writeFileSync(path.join(work,'package/src/main.cer'),text);const file=path.join(work,'complete.arb');
 const result=spawnSync(signer,['bundle','sign',path.join(work,'package'),'cel-bytecode-v2',path.join(work,'fixture.seed'),'fixture-only',String(counter),file],{cwd:root,windowsHide:true,encoding:'utf8',timeout:15000});assert.equal(result.status,0,result.stdout+result.stderr);fs.renameSync(file,bundle);
}
async function round(){
 const index=++sequence,record={kept:'through-continuous-updates',sequence:index,data:'x'.repeat(index%2?4096:16384)};
 await request('PUT','/record',JSON.stringify(record));lastRecord=record;
 assert.deepEqual(JSON.parse(await request('GET','/record')),record);
 const bytes=Buffer.alloc(index%2?1024:16384,index&255);assert.deepEqual(await request('POST','/echo',bytes),bytes);
 if(index%5===0)await request('PUT','/record','{broken',400);
 if(index%17===0){await request('GET','/__soak_fail','',503);assert.deepEqual(JSON.parse(await request('GET','/record')),record);}
 if(index%31===0){await request('GET','/__soak_timeout','',503);assert.deepEqual(JSON.parse(await request('GET','/record')),record);}
 if(index%7===0)await new Promise((resolve,reject)=>{const socket=net.connect(port,'127.0.0.1');socket.on('error',reject);socket.on('connect',()=>{socket.end('POST /echo HTTP/1.1\r\nHost: soak\r\nContent-Length: 100\r\n\r\nx');});socket.on('close',resolve);socket.setTimeout(2000,()=>socket.destroy());});
}
async function stopTraffic(){paused=true;await until(()=>!inRound,'workload did not quiesce',20000);}
function processSample(){
 const args=['-NoProfile','-NonInteractive','-File',path.join(__dirname,'soak-sample.ps1'),'-TargetProcessId',String(child.pid),'-NativeDirectory',nativeDir];
 const options={cwd:root,windowsHide:true,encoding:'utf8',timeout:15000};
 let result=spawnSync('pwsh.exe',args,options);
 if(result.error?.code==='ENOENT')result=spawnSync('powershell.exe',args,options);
 assert.ifError(result.error);assert.equal(result.status,0,result.stdout+result.stderr);return JSON.parse(result.stdout);
}
async function checkpoint(label,version){
 await stopTraffic();
 const health=JSON.parse(await request('GET','/health'));
 assert.equal(health.version,version);
 assert.equal(health.cache,'created-by-v1');
 assert.equal(health.snapshot,'GET-scratch');
 const after=eventNumber-1;
 const live=await until(()=>event(e=>e.event==='service_status'&&e.version===String(version)&&e.io?.sockets===1&&e.io.inflight===workers&&e.io.businessInflight===0&&e.waits.ready===0&&e.waits.replyBytes===0&&e.actors.every(a=>a.status!=='busy'),after),'resources did not settle');
 let allocation;
 if(events.some(e=>e.event==='allocation_status')){const beforeAllocation=eventNumber-1;allocation=await until(()=>event(e=>e.event==='allocation_status',beforeAllocation),'idle allocation sample',15000);}
 if(auditNative){
  const audit=allocation?.native;assert(audit,'native allocation audit is missing');assert(audit.cAllocatedBytes>0&&audit.dllRustAllocatedBytes>0,'both native C and DLL Rust paths must be audited');
  memoryCheck(audit.cLiveBytes===0,'native C allocations remain after idle');memoryCheck(audit.retiredLiveBytes===0,'retired DLL allocations remain');
  assert.equal(audit.unknownFrees,0,'unmatched native free');assert.equal(audit.duplicateAllocations,0,'duplicate native allocation');assert.equal(audit.invalidScopes,0,'unbalanced native invocation');assert.equal(audit.activeScopes,0,'native invocation remained active at idle');
 }
 const os=processSample(),sample={label,seconds:(Date.now()-started)/1000,rounds:sequence,version,os,runtime:live,allocation};samples.push(sample);fs.appendFileSync(path.join(work,'samples.jsonl'),JSON.stringify(sample)+'\n');
 assert.equal(os.pid,child.pid);assert.equal(live.lifecycle.actors,5);assert.equal(live.lifecycle.children,2);assert.equal(live.waits.pending,4);assert.equal(live.waits.registered,4);assert(live.waits.deadlineEntries<=limits.maxActors*8);
 const records=live.actors.filter(actor=>actor.actor==='Records');
 assert.equal(records.length,1);
 const firstRecords=samples[0].runtime.actors.find(actor=>actor.actor==='Records');
 assert.equal(records[0].id,firstRecords.id,'Records Actor identity changed');
 assert.equal(live.io.requestBytes,samples[0].runtime.io.requestBytes,'idle listener I/O reservations grew');
 if(baseline){assert.equal(os.startedUtc,baseline.os.startedUtc,'process identity changed');assert(os.handles<=baseline.os.handles+limits.handleGrowth,'handle growth');assert(os.threads<=baseline.os.threads+limits.threadGrowth,'thread growth');memoryCheck(os.privateBytes<=baseline.os.privateBytes+limits.privateGrowthBytes,'private memory exceeded warm baseline');assert(os.privateBytes<=512*1024*1024,'diagnostic safety ceiling');}
 if(native){assert.equal(os.nativeModules.length,1,'old native module remained loaded');assert(live.actors.every(a=>a.version===String(version)),'Actor retained an old version');}
 console.log(JSON.stringify({directory:relative(work),backend:metadata.backend,label,seconds:Math.round(sample.seconds),rounds:sequence,version,privateMiB:+(os.privateBytes/1048576).toFixed(2),handles:os.handles,threads:os.threads,recordsId:records[0].id,nativeModules:os.nativeModules.length,allocation,memoryViolations:memoryViolations.length}));paused=false;return sample;
}
function memoryTrend(){
 const steady=samples.filter(s=>s.label!=='cold'&&s.seconds>=warmup),tail=steady.filter(s=>s.seconds>=seconds*.6),median=values=>{values.sort((a,b)=>a-b);return values[Math.floor(values.length/2)];};
 if(seconds<600||tail.length<4)return {evaluated:false,reason:'probe too short for a sustained memory trend'};
 const count=Math.max(1,Math.floor(tail.length/3)),first=median(tail.slice(0,count).map(s=>s.os.privateBytes)),last=median(tail.slice(-count).map(s=>s.os.privateBytes)),meanX=tail.reduce((n,s)=>n+s.seconds/60,0)/tail.length,meanY=tail.reduce((n,s)=>n+s.os.privateBytes,0)/tail.length;
 let covariance=0,variance=0;for(const sample of tail){const x=sample.seconds/60-meanX;covariance+=x*(sample.os.privateBytes-meanY);variance+=x*x;}
 const slope=variance?covariance/variance:0;memoryCheck(last-first<=limits.privateTailGrowthBytes,'late private memory growth');memoryCheck(slope<=limits.privateTailSlopeBytesPerMinute,'late private memory slope');return {evaluated:true,samples:tail.length,firstMedianBytes:first,lastMedianBytes:last,growthBytes:last-first,slopeBytesPerMinute:slope};
}
async function main(){
 port=await openPort();const initial=path.join(work,'initial.cer');fs.writeFileSync(initial,source(1));if(primeWatch)await sign(source(1),1);const config=path.join(work,'service.conf');fs.writeFileSync(config,`[server]\nhost=127.0.0.1\nport=${port}\n[service]\nworkers=${workers}\nrequest_ms=5000\nwrite_ms=1000\n`);
 const args=['run',initial,'--allow-io','--service','--workers',String(workers),'--control-handler','Server::Run','--control-handler','Worker::Run','--request-timeout-ms','1500','--max-actors',String(limits.maxActors),'--service-status-ms','1000','--upgrade-bundle',bundle,'--upgrade-trust','fixture-only='+path.join(work,'fixture.pub'),'--upgrade-entry','http','--json'];if(native)args.push('--native-segments',nativeDir);args.push('--',relative(config));
 child=spawn(binary,args,{cwd:root,windowsHide:true,stdio:['ignore','pipe','pipe']});child.stdout.on('data',b=>stdout+=b);let lines='';child.stderr.on('data',b=>{stderrFile.write(b);stderrTail=(stderrTail+b).slice(-16000);lines+=b;for(;;){const at=lines.indexOf('\n');if(at<0)break;const line=lines.slice(0,at).trim();lines=lines.slice(at+1);if(line.startsWith('{'))try{const value=JSON.parse(line);events.push({...value,observed:eventNumber++});if(events.length>512)events.shift();}catch{}}});
 exit=new Promise((resolve,reject)=>{child.once('error',reject);child.once('close',code=>{closed=true;exitCode=code;resolve(code);});});
 await until(async()=>{try{await request('GET','/health');return true;}catch(error){check();return false;}},'service startup',90000);started=Date.now();await round();
 await checkpoint('cold',1);workload=(async()=>{while(!stopping){if(paused){await pause(25);continue;}inRound=true;try{await round();}finally{inRound=false;}await pause(750);}})().catch(error=>{workError=error;});
 let version=1,nextSample=interval,nextUpdate=warmup,applied=0;
 while((Date.now()-started)/1000<seconds){check();const elapsed=(Date.now()-started)/1000;
  if(!baseline&&elapsed>=warmup){baseline=await checkpoint('warm',version);nextUpdate=warmup+(seconds-warmup)/(updates+1);}
  if(baseline&&applied<updates&&elapsed>=nextUpdate){
   const before=eventNumber-1;await sign(source(version+1),version+1);const publication=await until(()=>event(e=>e.event==='publication'&&e.ok&&e.counter===String(version+1),before),'signed update');publications.push(publication);version++;applied++;nextUpdate=warmup+(seconds-warmup)*(applied+1)/(updates+1);
   await stopTraffic();const health=JSON.parse(await request('GET','/health'));assert.equal(health.version,version);assert.equal(health.migration,2);assert.deepEqual(JSON.parse(await request('GET','/record')),lastRecord);await checkpoint('update-'+applied,version);
  }
  if(elapsed>=nextSample){await checkpoint('periodic',version);nextSample=elapsed+interval;}
  await pause(100);
 }
 assert.equal(applied,updates);stopping=true;await stopTraffic();await workload;check();await checkpoint('final',version);paused=true;
 const trend=memoryTrend(),before=eventNumber-1;await sign(source(version+100),version);await until(()=>event(e=>e.event==='publication'&&!e.ok,before),'replay rejection');assert.equal(JSON.parse(await request('GET','/health')).version,version);
 await request('POST','/shutdown');assert.equal(await Promise.race([exit,pause(10000).then(()=>{throw Error('shutdown deadline');})]),0);assert(JSON.parse(stdout).ok);
 const stopped=event(e=>e.event==='service_stopped');assert(stopped);assert.deepEqual(stopped.actors,[]);assert.equal(stopped.io,null,'I/O driver remained attached');assert.equal(stopped.waits.registered,0);assert.equal(stopped.waits.replyBytes,0);assert.equal(stopped.waits.deadlineEntries,0);
 const nativeStopped=event(e=>e.event==='native_allocation_stopped')?.native;
 if(auditNative){assert(nativeStopped,'final native allocation snapshot missing');assert.equal(nativeStopped.retiredImages,updates+1);memoryCheck(nativeStopped.liveBlocks===0,'native allocations remain after shutdown');assert.equal(nativeStopped.activeScopes,0);assert.equal(nativeStopped.unknownFrees,0);}
 const listener=net.createServer();await new Promise((resolve,reject)=>{listener.once('error',reject);listener.listen(port,'127.0.0.1',resolve);});await new Promise(r=>listener.close(r));
 if(native){const initialUsage=readJson(path.join(nativeDir,'usage.json'));assert(initialUsage.executions>0);assert.equal(initialUsage.fallback,false);for(const entry of fs.readdirSync(nativeDir,{withFileTypes:true})){if(entry.isDirectory()&&entry.name.startsWith('release-')){const usage=readJson(path.join(nativeDir,entry.name,'usage.json'));assert(usage.executions>0);assert.equal(usage.fallback,false);}}}
 const summary={...metadata,ok:memoryViolations.length===0,functionalOk:true,memoryViolations,durationSeconds:(Date.now()-started)/1000,rounds:sequence,consecutiveUpdates:publications.length,samples:samples.length,baseline,final:samples.at(-1),trend,stopped,nativeStopped,recordPreserved:true,additiveMigrationPreserved:true,replayRejected:true,cleanShutdown:true,portReleased:true};fs.writeFileSync(path.join(work,'summary.json'),JSON.stringify(summary,null,2)+'\n');console.log(JSON.stringify({directory:relative(work),ok:summary.ok,backend:metadata.backend,durationSeconds:summary.durationSeconds,rounds:sequence,updates:publications.length,trend,memoryViolations}));if(!summary.ok)process.exitCode=1;
}
const readJson=file=>JSON.parse(fs.readFileSync(file,'utf8'));
main().catch(error=>{fs.writeFileSync(path.join(work,'failure.json'),JSON.stringify({error:error.stack,metadata,samples,publications},null,2)+'\n');console.error(error.stack+'\ndirectory='+relative(work));process.exitCode=1;}).finally(async()=>{stopping=true;paused=false;if(child&&!closed){child.kill();await Promise.race([exit,pause(5000)]);}if(workload)await workload;fs.writeFileSync(path.join(work,'stdout.log'),stdout);await new Promise(resolve=>stderrFile.end(resolve));});
