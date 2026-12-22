// Finite F4 integration check: the SAME HTTP source on two native TCP nodes.
// Fixed public cookie/signing key are fixtures only. No performance workload.
const { replaceOnce } = require('./fixture-source.cjs');
const fs=require('fs'),path=require('path'),net=require('net'),http=require('http'),crypto=require('crypto'),assert=require('assert/strict');
const {spawn,spawnSync}=require('child_process');
const root=path.resolve(__dirname,'../..'),native=!process.argv.includes('--managed');
const work=fs.mkdtempSync(path.join(root,'target',`http-node-${process.pid}-${native?'native':'managed'}-`)),binary=path.resolve(process.env.CEL_TEST_BINARY||path.join(root,'target/debug/cel.exe'));
fs.mkdirSync(path.join(work,'package/src'),{recursive:true});fs.mkdirSync(path.join(work,'package/metadata'),{recursive:true});
const env={...process.env,CEL_F4_FIXTURE_COOKIE:'public-f4-integration-cookie'},children=[],sockets=new Set();
const pause=ms=>new Promise(r=>setTimeout(r,ms)),relative=p=>path.relative(root,p).split(path.sep).join('/');
let blocked=false,proxy,front,back;
function start(name,exe,args){
 const state={name,stdout:'',stderr:'',events:[],closed:false};
 state.child=spawn(exe,args,{cwd:root,env,windowsHide:true,stdio:['ignore','pipe','pipe']});children.push(state);
 let lines='';state.child.stdout.on('data',b=>{state.stdout+=b;lines+=b;for(;;){const i=lines.indexOf('\n');if(i<0)break;const line=lines.slice(0,i);lines=lines.slice(i+1);try{state.events.push(JSON.parse(line));}catch{}}});
 state.child.stderr.on('data',b=>state.stderr+=b);state.exit=new Promise(r=>state.child.once('close',code=>{state.closed=true;state.code=code;r(code);}));return state;
}
async function until(action,label,ms=60000){const end=Date.now()+ms;for(;;){const value=await action();if(value)return value;if(Date.now()>end)throw Error(label+': '+children.map(c=>c.name+' '+c.stdout+c.stderr).join('\n'));await pause(25);}}
async function port(){const server=net.createServer();await new Promise(r=>server.listen(0,'127.0.0.1',r));const p=server.address().port;await new Promise(r=>server.close(r));return p;}
function request(p,method,target,body=Buffer.alloc(0)){return new Promise((resolve,reject)=>{
 const req=http.request({host:'127.0.0.1',port:p,path:target,method,agent:false,headers:{Connection:'close','Content-Length':Buffer.byteLength(body)}},res=>{const parts=[];res.on('data',b=>parts.push(b));res.on('end',()=>resolve({status:res.statusCode,body:Buffer.concat(parts),headers:res.headers}));});
 req.setTimeout(8000,()=>req.destroy(Error('HTTP deadline')));req.on('error',reject);req.end(body);
});}
async function ok(p,method,target,body){const res=await request(p,method,target,body);assert.equal(res.status,200,res.body.toString());return res.body;}
async function ready(p){await until(async()=>{if(front.closed)throw Error(front.stdout+front.stderr);try{return (await request(p,'GET','/health')).status===200;}catch{return false;}},'HTTP startup');}
function checked(args){const result=spawnSync(binary,args,{cwd:root,env,windowsHide:true,encoding:'utf8',timeout:20000});assert.equal(result.status,0,result.stdout+result.stderr);return result;}
const seed=Buffer.alloc(32,94),key=crypto.createPrivateKey({key:Buffer.concat([Buffer.from('302e020100300506032b657004220420','hex'),seed]),format:'der',type:'pkcs8'});
fs.writeFileSync(path.join(work,'fixture.seed'),seed);fs.writeFileSync(path.join(work,'fixture.pub'),crypto.createPublicKey(key).export({format:'der',type:'spki'}).subarray(-32));
const source=fs.readFileSync(path.join(__dirname,'main.cer'),'utf8');
const schema=replaceOnce(source, 'requests:u64=0;', 'requests:u64=0;published:u64=2;');
const health=replaceOnce(schema, '"ok"=>std::json::boolean(true)', '"ok"=>std::json::boolean(true),"version"=>std::json::unsigned(state.published)');
// Only the generated fixture adds a slow operation to exercise expiration.
const next=replaceOnce(health, 'state.requests+=1,', 'state.requests+=1, if str_eq(target,"/__f4_slow") -> std::time::sleep_ms(250), return text_response(200,"slow",close); end,');
const initial=path.join(work,'initial.cer'),updated=path.join(work,'updated.cer'),bundle=path.join(work,'next.arb');fs.writeFileSync(initial,source);fs.writeFileSync(updated,next);
fs.writeFileSync(path.join(work,'package/cel.toml'),'name = "http-node-fixture"\nversion = "2.0.0"\n');
fs.writeFileSync(path.join(work,'package/metadata/spawn-entries.txt'),'CEL-SOURCE-SPAWN-1\nrecords|src/main.cer|Records|1|Handle|no-io|-\n');
function sign(text,counter){fs.writeFileSync(path.join(work,'package/src/main.cer'),text);const tmp=path.join(work,'complete.arb');checked(['bundle','sign',path.join(work,'package'),'cel-bytecode-v2',path.join(work,'fixture.seed'),'fixture-only',String(counter),tmp]);fs.renameSync(tmp,bundle);}
async function main(){
 const discovery=await port(),listener=await port(),httpPort=await port();
 proxy=net.createServer(incoming=>{if(blocked){incoming.destroy();return;}const outgoing=net.connect(listener,'127.0.0.1');for(const s of [incoming,outgoing]){sockets.add(s);s.on('error',()=>{});s.on('close',()=>sockets.delete(s));}incoming.on('close',()=>outgoing.destroy());outgoing.on('close',()=>incoming.destroy());incoming.pipe(outgoing).pipe(incoming);});
 await new Promise(r=>proxy.listen(0,'127.0.0.1',r));const advertised=proxy.address().port;
 const daemon=start('discovery',path.resolve(process.env.CEL_TEST_NODED||path.join(root,'target/debug/cel-noded.exe')),['--listen',`127.0.0.1:${discovery}`]);await until(()=>daemon.stdout.includes('listening'),'discovery startup');
 const nodeArgs=['--discovery',`127.0.0.1:${discovery}`,'--cookie-env','CEL_F4_FIXTURE_COOKIE','--node-timeout-ms','30000','--node-reconnect-ms','50','--node-reconnect-max-ms','100','--node-heartbeat-ms','250','--node-dead-ms','1000','--node-credit-frames','2'];
 const backArgs=['serve-node',initial,'--actor','Records','--export','records','--export-handler','Handle','--node','beta@127.0.0.1','--accept','alpha@127.0.0.1',...nodeArgs,'--node-listen',`127.0.0.1:${listener}`,'--node-advertise',`127.0.0.1:${advertised}`,'--upgrade-bundle',bundle,'--upgrade-trust','fixture-only='+path.join(work,'fixture.pub'),'--upgrade-entry','records'];
 const checkDir=path.join(work,'check-only');const checkArgs=backArgs.slice(0,backArgs.indexOf('--upgrade-bundle'));checkArgs[checkArgs.indexOf('CEL_F4_FIXTURE_COOKIE')]='CEL_F4_CHECK_ONLY_UNSET';checked([...checkArgs,'--check','--native-segments',checkDir]);assert(!fs.existsSync(checkDir));
 if(native)backArgs.push('--native-segments',path.join(work,'backend-native'));back=start('backend',binary,backArgs);
 const config=path.join(work,'service.conf');fs.writeFileSync(config,`[server]\nhost=127.0.0.1\nport=${httpPort}\n[service]\nworkers=2\nrequest_ms=3000\nwrite_ms=1000\n[records]\nnode=beta@127.0.0.1\nexport=records\n`);
 function startFront(file,schema,name){const args=['run',file,'--allow-io','--service','--control-handler','Server::Run','--control-handler','Worker::Run','--request-timeout-ms','1000','--node','alpha@127.0.0.1','--connect','beta@127.0.0.1',...nodeArgs,'--schema-version',String(schema),'--json'];if(native)args.push('--native-segments',path.join(work,name+'-native'));args.push('--',relative(config));return start(name,binary,args);}
 front=startFront(initial,1,'front-v1');await ready(httpPort);await until(()=>back.events.some(e=>e.event==='ready'),'backend startup');
 const value={kept:'remote-record',nested:{tags:['一','two'],n:7}};assert.deepEqual(JSON.parse(await ok(httpPort,'PUT','/record',JSON.stringify(value))),value);
 const bytes=Buffer.from([0,1,127,128,255,13,10]);assert.deepEqual(await ok(httpPort,'POST','/echo',bytes),bytes);
 blocked=true;for(const s of sockets)s.destroy();
 const failed=await request(httpPort,'GET','/record');assert.equal(failed.status,503);assert.equal(failed.headers.connection,'close');assert(!front.closed);assert(!back.closed);
 blocked=false;await ready(httpPort);assert.deepEqual(JSON.parse(await ok(httpPort,'GET','/record')),value);
 assert(back.events.some(e=>e.event==='node_down'));assert(back.events.filter(e=>e.event==='node_up').length>=2);
 sign(next,2);const publication=await until(()=>back.events.find(e=>e.event==='publication'&&e.ok&&e.counter==='2'),'native export publication');assert.equal(publication.schemaVersion,2);
 const incompatible=await request(httpPort,'GET','/record');assert.equal(incompatible.status,503,'old contract must not decode the new revision');
 if(native){for(const file of fs.readdirSync(path.join(work,'backend-native')).filter(f=>f.endsWith('.dll')))fs.unlinkSync(path.join(work,'backend-native',file));}
 // Shutdown must remain available locally when the business backend cannot
 // be imported (see the reference service's local shutdown handling).
 await ok(httpPort,'POST','/shutdown');await until(()=>front.closed,'front-v1 shutdown',5000);assert.equal(front.code,0,front.stdout+front.stderr);
 front=startFront(updated,2,'front-v2');await ready(httpPort);assert.equal(JSON.parse(await ok(httpPort,'GET','/health')).version,2);assert.deepEqual(JSON.parse(await ok(httpPort,'GET','/record')),value);
 const before=back.events.length;sign(replaceOnce(next, 'published:u64=2','published:u64=3'),2);await until(()=>back.events.slice(before).some(e=>e.event==='publication'&&!e.ok),'counter replay rejection');assert.equal(JSON.parse(await ok(httpPort,'GET','/health')).version,2);
 await ok(httpPort,'POST','/shutdown');await until(()=>front.closed,'front-v2 shutdown',5000);assert.equal(front.code,0,front.stdout+front.stderr);
 const marker=path.join(work,'monitor-armed'),probeSource=path.join(work,'probe.cer');
 const helpersEnd = next.indexOf('\nsend_close(');
 assert(helpersEnd >= 0, 'missing send_close declaration');
 fs.writeFileSync(probeSource,next.slice(0,helpersEnd)+`
main(): Result<bool,String> ->
 target=remote(Records,"beta@127.0.0.1","records")?,
 // The finite remote budget must report an error, leaving control usable.
 expired=remote_request(target,Records::Handle("GET","/__f4_slow",<<>>,true)),
 case receive(expired,Records::Handle,2000) of Ok(value) -> begin return Err("deadline did not publish a failure"); end; Err(error) -> begin assert(str_contains(error,"DeadlineExceeded") orelse str_contains(error,"Cancelled")); end end,
 // Explicitly cancelled replies must never satisfy a subsequent Ref.
 cancelled=remote_request(target,Records::Handle("GET","/__f4_slow",<<>>,true)),
 case receive(cancelled,Records::Handle,1)? of Some(value) -> begin return Err("slow reply arrived early"); end; None -> begin cancel_request(cancelled); end end,
 std::time::sleep_ms(300),
 fast=remote_request(target,Records::Handle("GET","/record",<<>>,true)),
 case receive(fast,Records::Handle,2000)? of Some(value) -> begin assert(str_contains(std::text::decode_utf8(value?)?,"remote-record")); end; None -> begin return Err("fresh reply lost"); end end,
 monitor=monitor_remote(target,Records),
 barrier=remote_request(target,Records::Handle("GET","/health",<<>>,true)),
 case receive(barrier,Records::Handle,2000)? of Some(value) -> begin value?; end; None -> begin return Err("monitor barrier lost"); end end,
 std::fs::write_text("${relative(marker)}","armed")?,
 case remote_down(monitor,Records,5000) of Some(event) -> begin assert(str_eq(event.kind,"node_down")); end; None -> begin return Err("monitor missed disconnect"); end end,
 demonitor_remote(monitor,Records),
 stale=remote_request(target,Records::Handle("GET","/record",<<>>,true)),
 case receive(stale,Records::Handle,2000) of Err(error) -> begin end; Ok(value) -> begin return Err("stale reference was accepted"); end end,
 attempts:u64=0,
 while attempts<50{
  case remote(Records,"beta@127.0.0.1","records") of
   Ok(reconnected) -> begin pending=remote_request(reconnected,Records::Handle("GET","/record",<<>>,true));
    case receive(pending,Records::Handle,2000) of Ok(reply) -> begin case reply of Some(value) -> begin assert(str_contains(std::text::decode_utf8(value?)?,"remote-record"));return Ok(true); end; None -> begin cancel_request(pending); end end end; Err(error) -> begin cancel_request(pending); end end
   end; Err(error) -> begin end
  end,
  std::time::sleep_ms(50),attempts+=1
 },
 Err("reimport never recovered").
`);
 const probeArgs=['run',probeSource,'--allow-io','--service','--request-timeout-ms','100','--node','alpha@127.0.0.1','--connect','beta@127.0.0.1',...nodeArgs,'--schema-version','2','--json'];if(native)probeArgs.push('--native-segments',path.join(work,'probe-native'));
 const probe=start('probe',binary,probeArgs);await until(()=>{if(probe.closed)throw Error(probe.stdout+probe.stderr);return fs.existsSync(marker);},'monitor setup');
 blocked=true;for(const s of sockets)s.destroy();await pause(150);blocked=false;
 await until(()=>probe.closed,'native request lifecycle and monitor',15000);assert.equal(probe.code,0,probe.stdout+probe.stderr);assert.equal(JSON.parse(probe.stdout).ok,true);assert.deepEqual(JSON.parse(probe.stdout).result.value,{variant:'Ok',value:true});
 // Reuse the existing typed fixture to cover Vec/Map/struct values in the
 // newly enabled native node path, without creating another service example.
 back.child.kill();await until(()=>back.closed,'fixture backend cleanup',5000);await pause(100);
 const typedArgs=['serve-node','examples/remote-ref/service.cer','--actor','Counter','--export','counter','--export-handler','Add','--export-handler','Mirror','--export-handler','Merge','--max-requests','3','--node','beta@127.0.0.1','--accept','alpha@127.0.0.1',...nodeArgs,'--node-listen',`127.0.0.1:${listener}`,'--node-advertise',`127.0.0.1:${advertised}`];
 const clientArgs=['run','examples/remote-ref/client.cer','--node','alpha@127.0.0.1','--connect','beta@127.0.0.1',...nodeArgs,'--json'];
 if(native){typedArgs.push('--native-segments',path.join(work,'typed-server-native'));clientArgs.push('--native-segments',path.join(work,'typed-client-native'));}
 const typed=start('typed-server',binary,typedArgs),client=start('typed-client',binary,clientArgs);await until(()=>client.closed,'typed native values');await until(()=>typed.closed,'typed server drain',5000);
 assert.equal(client.code,0,client.stdout+client.stderr);assert.equal(typed.code,0,typed.stdout+typed.stderr);assert.deepEqual(JSON.parse(client.stdout).result.value,{variant:'Ok',value:{variant:'Some',value:['hello','actor','remote']}});
 const mirrored=typed.events.find(e=>e.event==='remote_request'&&e.handler===5);assert(mirrored);assert.equal(mirrored.report.ok,true);assert.deepEqual(mirrored.report.result.value,{title:'owned',words:['typed'],counts:[{key:'hello',value:'1'}],data:{encoding:'hex',data:'0001ff'}});
 const server=net.createServer();await new Promise((r,j)=>{server.once('error',j);server.listen(httpPort,'127.0.0.1',r);});await new Promise(r=>server.close(r));
 if(native){for(const name of ['front-v1-native','front-v2-native']){const usage=JSON.parse(fs.readFileSync(path.join(work,name,'usage.json')));assert(usage.executions>0);assert.equal(usage.fallback,false);}const dir=path.join(work,'backend-native',fs.readdirSync(path.join(work,'backend-native')).find(n=>n.startsWith('release-2-')));const usage=JSON.parse(fs.readFileSync(path.join(dir,'usage.json')));assert(usage.executions>0);assert.equal(usage.fallback,false);}
 const summary={backend:native?'native':'managed',cookieHandshake:true,tcp:true,creditFrames:2,remoteJson:true,binaryRoundtrip:true,typedCollectionsRoundtrip:true,disconnect503:true,reconnectPreservesState:true,signedExportUpdate:true,oldContractRejected:true,matchingSchemaReimport:true,replayRejected:true,remoteDeadlinePublishesFailure:true,cancelledReplyIsolated:true,remoteMonitorDown:true,staleReferenceRejected:true,reimportAfterReconnect:true,checkOnlyWithoutCookieOrArtifacts:true,frontendCleanExit:true,httpPortReleased:true,oldNativeDllUnloaded:native,fullTests:false,benchmarks:false};fs.writeFileSync(path.join(work,'summary.json'),JSON.stringify(summary,null,2)+'\n');console.log(JSON.stringify({directory:relative(work),...summary}));
}
main().catch(e=>{console.error(e.stack);process.exitCode=1;}).finally(async()=>{for(const s of sockets)s.destroy();if(proxy)proxy.close();for(const c of children){fs.writeFileSync(path.join(work,c.name+'.stdout.log'),c.stdout);fs.writeFileSync(path.join(work,c.name+'.stderr.log'),c.stderr);if(!c.closed)c.child.kill();}await Promise.all(children.map(c=>c.exit));});





