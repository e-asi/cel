// Focused signed-update check of the SAME reference service. Fixed public
// fixture keys below are for this check only, never production signing keys.
const { replaceOnce } = require('./fixture-source.cjs');
const fs=require('fs'),path=require('path'),net=require('net'),http=require('http'),https=require('https'),crypto=require('crypto'),assert=require('assert'),{spawn,spawnSync}=require('child_process');
const root=path.resolve(__dirname,'../..'),native=process.argv.includes('--native'),secure=process.argv.includes('--tls'),status=process.argv.includes('--status'),liveEvents=process.argv.includes('--events'),work=fs.mkdtempSync(path.join(root,'target',`http-online-cli-${process.pid}-${native?'native':'managed'}${secure?'-tls':''}-`)),binary=path.resolve(process.env.CEL_TEST_BINARY||path.join(root,'target/debug/cel.exe'));
if(liveEvents&&!status)throw Error('--events requires --status');
const revisionsAt=process.argv.indexOf('--revisions'),revisions=revisionsAt<0?1:Number(process.argv[revisionsAt+1]);
assert(Number.isInteger(revisions)&&revisions>=1&&revisions<=10,'--revisions must be 1..10');
fs.mkdirSync(path.join(work,'package/src'),{recursive:true});fs.mkdirSync(path.join(work,'package/metadata'),{recursive:true});
const pause=ms=>new Promise(r=>setTimeout(r,ms)),relative=p=>path.relative(root,p).split(path.sep).join('/');
const seed=Buffer.alloc(32,93),privateKey=crypto.createPrivateKey({key:Buffer.concat([Buffer.from('302e020100300506032b657004220420','hex'),seed]),format:'der',type:'pkcs8'}),pub=crypto.createPublicKey(privateKey).export({format:'der',type:'spki'}).subarray(-32);
fs.writeFileSync(path.join(work,'fixture.seed'),seed);fs.writeFileSync(path.join(work,'fixture.pub'),pub);
fs.writeFileSync(path.join(work,'package/metadata/spawn-entries.txt'),'CEL-SOURCE-SPAWN-1\nhttp|src/main.cer|Server|1|Run|io|-\n');
fs.writeFileSync(path.join(work,'package/cel.toml'),'name = "http-online-fixture"\nversion = "2.0.0"\n');
let source=fs.readFileSync(path.join(__dirname,'main.cer'),'utf8');
if(liveEvents){
 source=replaceOnce(source, 'actor Records{', 'f5_fault(): Result<Binary,String> -> print("release-failure\\n"), std::time::sleep_ms(10), assert(false), Err("unreachable").\nactor Records{');
 source=replaceOnce(source, 'state.requests+=1,', 'state.requests+=1, if str_eq(target,"/__f5_fail") -> return f5_fault() end,');
}
const schema=replaceOnce(source, 'requests:u64=0;', 'requests:u64=0;published:u64=2;');
const next=replaceOnce(schema, '"ok"=>std::json::boolean(true)', '"ok"=>std::json::boolean(true),"version"=>std::json::unsigned(state.published)');
const bundle=path.join(work,'next.arb'),nativeDir=path.join(work,'native');let child,stdout='',stderr='',closed=false;const events=[];
async function port(){const server=net.createServer();await new Promise(r=>server.listen(0,'127.0.0.1',r));const p=server.address().port;await new Promise(r=>server.close(r));return p;}
function request(p,method,target,body='',expected=200){return new Promise((resolve,reject)=>{const req=(secure?https:http).request({host:'127.0.0.1',port:p,path:target,method,agent:false,...(secure?{servername:'localhost',ca:fs.readFileSync(path.join(__dirname,'tls/ca.pem'))}:{}),headers:{Connection:'close','Content-Length':Buffer.byteLength(body)}},res=>{let text='';res.on('data',b=>text+=b);res.on('end',()=>{try{assert.equal(res.statusCode,expected,text);resolve(text);}catch(e){reject(e);}});});req.setTimeout(8000,()=>req.destroy(Error('HTTP deadline')));req.on('error',reject);req.end(body);});}
async function waitEvent(predicate,after=0){const until=Date.now()+60000;for(;;){const event=events.slice(after).find(predicate);if(event)return event;if(closed||Date.now()>until)throw Error('publication missing: '+stdout+stderr);await pause(20);}}
function sign(text,counter){fs.writeFileSync(path.join(work,'package/src/main.cer'),text);const temp=path.join(work,'complete.arb');const result=spawnSync(binary,['bundle','sign',path.join(work,'package'),'cel-bytecode-v2',path.join(work,'fixture.seed'),'fixture-only',String(counter),temp],{cwd:root,windowsHide:true,encoding:'utf8',timeout:15000});assert.equal(result.status,0,result.stdout+result.stderr);fs.renameSync(temp,bundle);}
async function main(){
 const p=await port(),config=path.join(work,'service.conf');fs.writeFileSync(config,`[server]\nhost=127.0.0.1\nport=${p}\ntls=${secure}\ncert=examples/http-service/tls/cert.pem\nkey=examples/http-service/tls/key.pem\n[service]\nworkers=2\nrequest_ms=15000\nwrite_ms=1000\n`);
 const initial=liveEvents?path.join(work,'initial.cer'):'examples/http-service/main.cer';if(liveEvents)fs.writeFileSync(initial,source);
 const args=['run',initial,'--allow-io','--service','--control-handler','Server::Run','--control-handler','Worker::Run','--upgrade-bundle',bundle,'--upgrade-trust','fixture-only='+path.join(work,'fixture.pub'),'--upgrade-entry','http','--json'];if(status)args.push('--service-status-ms','100');if(native)args.push('--native-segments',nativeDir);args.push('--',relative(config));
 child=spawn(binary,args,{cwd:root,windowsHide:true,stdio:['ignore','pipe','pipe']});child.stdout.on('data',b=>stdout+=b);let lines='';child.stderr.on('data',b=>{stderr+=b;lines+=b;for(;;){const i=lines.indexOf('\n');if(i<0)break;const line=lines.slice(0,i).trim();lines=lines.slice(i+1);if(line.startsWith('{')){try{const item=JSON.parse(line);if(item.event==='publication'||item.event?.startsWith('service_'))events.push(item);}catch{}}}});const exit=new Promise(r=>child.once('close',code=>{closed=true;r(code);}));
 const until=Date.now()+60000;for(;;){try{await request(p,'GET','/health');break;}catch(e){if(closed||Date.now()>until)throw Error('startup: '+stdout+stderr);await pause(20);}}
 await request(p,'PUT','/record','{"kept":"across-cli-update"}');
 if(liveEvents){await request(p,'GET','/__f5_fail','',503);const failed=await waitEvent(e=>e.event==='service_turn_failed'&&e.actor==='Records'&&e.version==='1');assert(failed.stack.some(f=>f.function==='f5_fault'));assert(events.some(e=>e.event==='service_log'&&e.turnId===failed.turnId&&e.version==='1'));}
 sign(next,2);const applied=await waitEvent(e=>e.ok&&e.counter==='2');assert(applied.actors>=4);
 assert.equal(JSON.parse(await request(p,'GET','/health')).version,2);assert.equal(JSON.parse(await request(p,'GET','/record')).kept,'across-cli-update');
 // Status deliberately reports busy/null when the Actor mutex is occupied.
 // Wait for an observable Records version instead of assuming the first
 // catalog-v2 sample can also inspect every Actor.
 if(status){const live=await waitEvent(e=>e.event==='service_status'&&e.version==='2'&&e.actors.some(a=>a.actor==='Records'&&a.version==='2'));assert.equal(live.schemaVersion,2);assert.equal(live.backend,native?'native':'managed');}
 if(liveEvents){await request(p,'GET','/__f5_fail','',503);const failed=await waitEvent(e=>e.event==='service_turn_failed'&&e.actor==='Records'&&e.version==='2');assert.equal(failed.schemaVersion,2);assert.equal(failed.release,applied.release);assert(failed.stack.some(f=>f.function==='f5_fault'));assert(events.some(e=>e.event==='service_log'&&e.turnId===failed.turnId&&e.version==='2'&&e.release===applied.release));}
 if(native){const until=Date.now()+2000;for(const file of fs.readdirSync(nativeDir).filter(n=>n.endsWith('.dll'))){for(;;){try{fs.unlinkSync(path.join(nativeDir,file));break;}catch(e){if(Date.now()>until)throw e;await pause(20);}}}}
 for(let counter=3;counter<=revisions+1;counter++){
  const before=events.length,text=replaceOnce(next, 'std::json::unsigned(state.published)',`std::json::unsigned(${counter})`);
  sign(text,counter);const publication=await waitEvent(e=>e.ok&&e.counter===String(counter),before);assert(publication.actors>=4);
  assert.equal(JSON.parse(await request(p,'GET','/health')).version,counter);assert.equal(JSON.parse(await request(p,'GET','/record')).kept,'across-cli-update');
  if(status)await waitEvent(e=>e.event==='service_status'&&e.version===String(counter)&&e.actors.some(a=>a.actor==='Records'&&a.version===String(counter)),before);
  if(native){for(const file of fs.readdirSync(nativeDir).filter(n=>n.endsWith('.dll')))fs.unlinkSync(path.join(nativeDir,file));}
 }
 const before=events.length;sign(replaceOnce(next, 'published:u64=2','published:u64=99'),revisions+1);await waitEvent(e=>!e.ok,before);assert.equal(JSON.parse(await request(p,'GET','/health')).version,revisions+1);
 const checkNative=path.join(work,'check-only-native'),checkArgs=args.slice(0,args.indexOf('--'));const ni=checkArgs.indexOf('--native-segments');if(ni>=0)checkArgs.splice(ni,2);
 const checked=spawnSync(binary,[...checkArgs,'--check','--native-segments',checkNative,'--',relative(path.join(work,'missing.conf'))],{cwd:root,windowsHide:true,encoding:'utf8',timeout:15000});
 assert.equal(checked.status,0,checked.stdout+checked.stderr);assert(JSON.parse(checked.stdout).checkedOnly);assert(!fs.existsSync(checkNative));
 await request(p,'POST','/shutdown');assert.equal(await Promise.race([exit,pause(5000).then(()=>{throw Error('shutdown deadline');})]),0,stdout+stderr);assert(JSON.parse(stdout).ok);
 const server=net.createServer();await new Promise((r,j)=>{server.once('error',j);server.listen(p,'127.0.0.1',r);});await new Promise(r=>server.close(r));
 if(native){const version=fs.readdirSync(nativeDir).find(n=>n.startsWith(`release-${revisions+1}-`));const usage=JSON.parse(fs.readFileSync(path.join(nativeDir,version,'usage.json')));assert(usage.executions>0);assert.equal(usage.fallback,false);}
 const summary={backend:native?'native':'managed',tls:secure,verifiedCA:secure,signedCliUpdate:true,consecutiveUpdates:revisions,preservedRecord:true,replayRejected:true,checkOnly:true,cleanExit:true,portReleased:true,oldNativeDllUnloaded:native,liveVersionStatus:status,logsAndFailuresFollowVersion:liveEvents,fullTests:false,benchmarks:false};fs.writeFileSync(path.join(work,'summary.json'),JSON.stringify(summary,null,2)+'\n');console.log(JSON.stringify({directory:relative(work),...summary}));
}
main().catch(e=>{console.error(e.stack);process.exitCode=1;}).finally(()=>{fs.writeFileSync(path.join(work,'stdout.log'),stdout);fs.writeFileSync(path.join(work,'stderr.log'),stderr);if(child&&!closed)child.kill();});
