// F6 bounded, paced resource regression of the SAME service, not a benchmark.
const { replaceOnce } = require('./fixture-source.cjs');
const fs=require('fs'),path=require('path'),assert=require('assert/strict');
const {config,start,connect,exited,released,port,pause,active,work}=require('./freeze-check.cjs');
const native=process.argv.includes('--native'),name=native?'resources-native':'resources-managed';
const seconds=Number(process.env.CEL_RESOURCE_SECONDS||60);
assert(Number.isInteger(seconds)&&seconds>=10&&seconds<=3600,'CEL_RESOURCE_SECONDS must be 10..3600');
const events=s=>s.stderr.split('\n').slice(0,-1).filter(l=>l.startsWith('{')).map(l=>JSON.parse(l));
async function idle(server,after){
 after=Math.max(after,...events(server).filter(e=>e.event==='service_status').map(e=>e.elapsedMs));
 const end=Date.now()+6000;
 for(;;){const event=events(server).find(e=>e.event==='service_status'&&e.elapsedMs>after&&e.io?.sockets===1&&e.waits.ready===0&&e.waits.replyBytes===0);
  if(event)return event;if(server.closed||Date.now()>end)throw Error('idle resources did not settle: '+server.stderr.slice(-20000));await pause(40);}
}
async function main(){
 const original=fs.readFileSync(path.join(__dirname,'main.cer'),'utf8');
 const source=replaceOnce(original, 'state.requests+=1,', `scratch = std::table::new(1, 4096)?,
        assert(std::table::put(scratch, <<1>>, std::text::encode_utf8(clone(method)))?),
        case std::table::get(scratch, <<1>>)? of
            Some(saved) -> assert(str_eq(std::text::decode_utf8(saved)?, method));
            None -> return Err("missing request method")
        end,
        assert(std::table::close(scratch)?),
        case std::table::get(scratch, <<1>>) of
            Ok(_) -> return Err("closed request table is still readable");
            Err(_) -> begin end
        end,
        state.requests+=1,`);
 const fixture=path.join(work,name+'.cer');fs.writeFileSync(fixture,source);
 const p=await port(),server=start(name,config(name,p,450),native,['--service-status-ms','100','--output-bytes','65536','--max-actors','16'],fixture);let client;const samples=[];let rounds=0;
 try{
  client=await connect(server,p);assert.equal((await client.request('GET','/health')).status,200);client.destroy();
  const baseline=await idle(server,0);samples.push(baseline);const since=Date.now();
  do{
   client=await connect(server,p);const body=JSON.stringify({round:rounds,text:'bounded-resource-fixture'});
   assert.equal((await client.request('PUT','/record',body)).status,200);assert.equal(JSON.parse((await client.request('GET','/record')).body).round,rounds);
   assert.equal((await client.request('POST','/echo',Buffer.from([0,255,13,10]))).status,200);
   if(rounds%10===0)assert.equal((await client.request('PUT','/record','{broken')).status,400);
   client.destroy();
   if(rounds%10===0){const partial=await connect(server,p);partial.socket.write('POST /echo HTTP/1.1\r\nHost: local\r\nContent-Length: 100\r\n\r\nx');partial.destroy();}
   rounds++;await pause(350);
   if(rounds%20===0){await pause(2300);const sample=await idle(server,samples.at(-1).elapsedMs+100);samples.push(sample);checkIdle(sample,baseline);}
  }while(Date.now()-since<seconds*1000);
  await pause(2300);const final=await idle(server,samples.at(-1).elapsedMs+100);samples.push(final);checkIdle(final,baseline);
  client=await connect(server,p);const stats=await client.request('GET','/stats');assert.equal(stats.status,200);
  const closedRequestTables=JSON.parse(stats.body).requests;
  // Health, stats, three requests per round and one invalid PUT every tenth round.
  assert.equal(closedRequestTables,2+rounds*3+Math.ceil(rounds/10));
  assert.equal((await client.request('POST','/shutdown')).status,200);client.destroy();await exited(server);await released(p);
  const stopped=events(server).find(e=>e.event==='service_stopped');assert(stopped);assert.equal(stopped.error,null);assert.deepEqual(stopped.actors,[]);assert.equal(stopped.io,null);assert.equal(stopped.waits.closed,true);assert.equal(stopped.waits.replyBytes,0);assert.equal(stopped.waits.deadlineEntries,0);
  if(native){const usage=JSON.parse(fs.readFileSync(path.join(work,name+'-native/usage.json')));assert(usage.executions>0);assert.equal(usage.fallback,false);}
  const summary={backend:native?'native':'managed',durationMs:Date.now()-since,rounds,closedRequestTables,stableIdleResources:true,cleanShutdown:true,portReleased:true,samples,stopped,benchmarks:false,longDurationSoak:false};fs.writeFileSync(path.join(work,name+'-summary.json'),JSON.stringify(summary,null,2)+'\n');console.log(JSON.stringify({directory:work,backend:summary.backend,rounds,closedRequestTables,durationMs:summary.durationMs,stableIdleResources:true}));
 }finally{client?.destroy();if(!server.closed)server.child.kill();}
}
function checkIdle(sample,baseline){
 assert.equal(sample.lifecycle.actors,baseline.lifecycle.actors);assert.equal(sample.lifecycle.children,baseline.lifecycle.children);
 assert.equal(sample.waits.pending,baseline.waits.pending);assert.equal(sample.waits.registered,baseline.waits.registered);
 assert(sample.waits.deadlineEntries<=16*8,'deadline/timer tombstones exceeded both bounded heaps');
}
main().catch(e=>{console.error(e.stack);process.exitCode=1;}).finally(()=>{for(const server of active)server.child.kill();});
