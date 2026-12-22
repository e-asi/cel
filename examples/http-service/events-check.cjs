// F5 finite live-output/failure-location check on the SAME HTTP reference
// service, with fault/log hooks injected only into generated fixture source.
const { replaceOnce } = require('./fixture-source.cjs');
const fs=require('fs'),path=require('path'),assert=require('assert/strict');
const {spawnSync}=require('child_process');
const {config,start,connect,exited,released,port,pause,active,work}=require('./freeze-check.cjs');
const native=process.argv.includes('--native'),name=native?'events-native':'events-managed',unicode='界'.repeat(3000);
const read=server=>server.stderr.split('\n').filter(line=>line.startsWith('{')).map(line=>JSON.parse(line));
async function until(server,predicate){const end=Date.now()+5000;for(;;){const found=read(server).find(predicate);if(found)return found;if(server.closed||Date.now()>end)throw Error(server.stdout+server.stderr);await pause(10);}}
async function main(){
 const initial=fs.readFileSync(path.join(__dirname,'main.cer'),'utf8');
 const helpers=`f5_broken(): u64 -> print("helper-log\\n"), assert(false), 0.
f5_pending(): Result<Binary,String> -> print("turn-start\\n"), std::time::sleep_ms(600), value=f5_broken(), Err("unreachable").
f5_unicode(): Result<Binary,String> -> print("${unicode}"), text_response(200,"unicode",false).
`;
 const withHelpers=replaceOnce(initial, 'actor Records{', helpers+'actor Records{');
 const source=replaceOnce(withHelpers, 'state.requests+=1,', 'state.requests+=1, if str_eq(target,"/__f5_fail") -> return f5_pending() end, if str_eq(target,"/__f5_unicode") -> return f5_unicode() end,');
 const fixture=path.join(work,name+'.cer');fs.writeFileSync(fixture,source);const p=await port(),server=start(name,config(name,p,5000),native,['--service-status-ms','60000'],fixture);let client;
 try{
  client=await connect(server,p);assert.equal((await client.request('PUT','/record','{"kept":"after-failure"}')).status,200);
  let completed=false;const failed=client.request('GET','/__f5_fail').then(reply=>{completed=true;return reply;});
  const live=await until(server,e=>e.event==='service_log'&&e.text==='turn-start\n');assert.equal(completed,false,'print must be visible before turn completion and before the 60s snapshot');
  const reply=await failed;assert.equal(reply.status,503);await client.eof();client.destroy();
  const failure=await until(server,e=>e.event==='service_turn_failed'&&e.turnId===live.turnId);
  assert.equal(failure.actor,'Records');assert.equal(failure.handler,'Handle');assert.equal(failure.backend,native?'native':'managed');assert.equal(failure.version,'1');assert.equal(failure.schemaVersion,1);assert.equal(failure.phase,'execute');assert(failure.error.length>0);
  const position=failure.stack.find(frame=>frame.function==='f5_broken');assert(position,JSON.stringify(failure));assert(Number.isInteger(position.block));assert(Number.isInteger(position.operation));assert.equal(position.precision,native?'native-checkpoint':'jit-operation');assert(failure.stack.some(frame=>frame.function==='f5_pending'));
  client=await connect(server,p);assert.deepEqual(JSON.parse((await client.request('GET','/record')).body),{kept:'after-failure'});assert.equal((await client.request('GET','/__f5_unicode')).status,200);client.destroy();
  const wide=await until(server,e=>e.event==='service_log'&&e.text.startsWith('界'));await until(server,e=>e.event==='service_log'&&e.turnId===wide.turnId&&e.offset>0);
  const chunks=read(server).filter(e=>e.event==='service_log'&&e.turnId===wide.turnId);assert.equal(chunks.map(e=>e.text).join(''),unicode);let offset=0;for(const chunk of chunks){assert.equal(chunk.offset,offset);offset+=Buffer.byteLength(chunk.text);assert(Buffer.byteLength(chunk.text)<=8192);}
  client=await connect(server,p);assert.equal((await client.request('POST','/shutdown')).status,200);await exited(server);await released(p);
  const all=read(server),turn=all.filter(e=>e.event==='service_log'&&e.turnId===live.turnId);assert.equal(turn.map(e=>e.text).join(''),'turn-start\nhelper-log\n');
  assert.equal(all.filter(e=>e.event==='service_turn_failed'&&e.turnId===live.turnId).length,1);assert(!all.some(e=>e.event==='service_events_lost'));
  const numbered=all.filter(e=>e.sequence);assert(numbered.every((e,i)=>i===0||BigInt(numbered[i-1].sequence)<BigInt(e.sequence)));
  const report=JSON.parse(server.stdout);assert.equal(report.stdout.split('turn-start\n').length-1,1);assert.equal(report.stdout.split('helper-log\n').length-1,1);assert.equal(report.stdout.split(unicode).length-1,1);
  const stop=all.find(e=>e.event==='service_stopped');assert(stop);assert.equal(stop.error,null);assert.deepEqual(stop.actors,[]);
  if(native){const usage=JSON.parse(fs.readFileSync(path.join(work,name+'-native/usage.json')));assert(usage.executions>0);assert.equal(usage.fallback,false);}
  const tiny=path.join(work,name+'-quota.cer');fs.writeFileSync(tiny,'main(): u64 -> print("12345678"), std::time::sleep_ms(10), 9.');
  const args=['run',tiny,'--service','--service-status-ms','60000','--output-bytes','8','--json'];if(native)args.push('--native-segments',path.join(work,name+'-quota-native'));
  const exact=spawnSync(path.resolve(process.env.CEL_TEST_BINARY||path.resolve(__dirname,'../../target/debug/cel.exe')),args,{cwd:path.resolve(__dirname,'../..'),windowsHide:true,encoding:'utf8',timeout:30000});assert.equal(exact.status,0,exact.stdout+exact.stderr);assert.equal(JSON.parse(exact.stdout).stdout,'12345678');const printed=exact.stderr.split('\n').filter(line=>line.startsWith('{')).map(line=>JSON.parse(line)).filter(e=>e.event==='service_log');assert.equal(printed.map(e=>e.text).join(''),'12345678');
  const summary={backend:native?'native':'managed',liveBeforeReply:true,independentOfStatusInterval:true,failedTurnLocated:true,syncAndAsyncStack:true,mirPosition:true,utf8ChunkOffsets:true,finalCaptureExactlyOnce:true,outputChargedOnce:true,rollbackAndNextRequest:true,cleanExit:true,fullTests:false,benchmarks:false};fs.writeFileSync(path.join(work,name+'-summary.json'),JSON.stringify(summary,null,2)+'\n');console.log(JSON.stringify({directory:work,...summary}));
 }finally{client?.destroy();if(!server.closed)server.child.kill();}
}
main().catch(e=>{console.error(e.stack);process.exitCode=1;}).finally(()=>{for(const server of active)server.child.kill();});

