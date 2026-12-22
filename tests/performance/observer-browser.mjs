// node tests/performance/observer-browser.mjs <cel executable> <Chrome/Edge executable>
import {spawn,execFileSync} from 'node:child_process';
import {once} from 'node:events';
import {mkdtempSync,mkdirSync,writeFileSync,readFileSync} from 'node:fs';
import {join,resolve,dirname} from 'node:path';
import {rm} from 'node:fs/promises';
import {fileURLToPath} from 'node:url';
import {setTimeout as sleep} from 'node:timers/promises';
import assert from 'node:assert/strict';

const [binary,browser]=process.argv.slice(2,4).map(p=>resolve(p));
const rowCount=Number(process.argv[4]??111);
const startMode=process.argv[5]??'runtime';
if(!['runtime','cli'].includes(startMode))throw Error('Expected runtime or cli for Observer startup');
if(!Number.isSafeInteger(rowCount)||rowCount<97||rowCount>4294967295)throw Error('Expected 97 to 4294967295 rows');
if (!binary||!browser) throw Error('Pass paths to cel and Chrome or Edge');
const scratch=resolve(dirname(fileURLToPath(import.meta.url)),'../../target/tmp');
mkdirSync(scratch,{recursive:true});
const workspace=mkdtempSync(join(scratch,'cel-observer-'));
const env={...process.env,TMP:workspace,TEMP:workspace,TMPDIR:workspace};
const children=[];
let closeBrowser;
const start=(exe,args,stdio)=>{
  const proc=spawn(exe,args,{cwd:workspace,env,stdio,windowsHide:true});children.push(proc);
  return proc;
};
try {
  const project=join(workspace,'app'),bundle=join(workspace,'sample.ucp');
  mkdirSync(join(project,'src'),{recursive:true});
  writeFileSync(join(project,'cel.config'),'{app,sample}.\n{entry,main}.\n{src_dirs,["src"]}.\n');
  writeFileSync(join(project,'src','main.cer'),`module main;
actor Leaf {
    state { total:u64=7 }
    Init()->Result<bool,String> { return Ok(true); }
}
actor Branch {
    state {}
    Init()->Result<bool,String> {
        spec=supervise_start(Leaf::Init(),"temporary",4,1000,1000);
        ready=child_ready(spec,Leaf,2000)?;
        return Ok(true);
    }
}
actor Root {
    state {}
    Start()->Result<Option<ActorRef<Branch>>,String> {
        spec=supervise_start(Branch::Init(),"temporary",4,1000,1000);
        return child_ready(spec,Branch,2000);
    }
}
fn setup()->Result<Option<ActorRef<Branch>>,String> {
    root=spawn(Root);
    return call(root,Root::Start());
}
async fn main()->Result<u64,String>{
    branch=setup()?;
    t=std::table::new(${rowCount},${rowCount*16})?;n:u64=0;
    while n<${rowCount}{
        key=<<n%256,(n/256)%256,(n/65536)%256,(n/16777216)%256>>;
        std::table::put(t,key,<<1,2,3,4>>)?;n+=1;
    }
    ${startMode==='runtime'?'observer:start(0)?;':''}
    await std::time::sleep_ms(60000);return std::table::len(t);
}`);
  execFileSync(binary,['pack',project,'--out',bundle],{cwd:workspace,env,windowsHide:true});
  assert(!readFileSync(bundle).includes(Buffer.from('std.observer_assets')));
  const schedulers=50;
  const vm=start(binary,['run',bundle,...(startMode==='cli'?['--observer','127.0.0.1:0']:[]),'--schedulers',String(schedulers),'--timeout-ms','180000'],['ignore','ignore','pipe']);
  let logs='';vm.stderr.on('data',b=>{logs+=b.toString();});
  async function until(check,label,timeout=15000){
    const deadline=Date.now()+timeout;
    do{const value=await check();if(value)return value;if(vm.exitCode!==null)throw Error('cel exited '+logs.replace(/#[0-9a-f]+/g,'#…'));await sleep(35);}while(Date.now()<deadline);
    throw Error('timed out: '+label);
  }
  const url=await until(()=>logs.match(/http:\/\/127\.0\.0\.1:\d+\/#[0-9a-f]+/)?.[0],'Observer startup',90000);
  const chrome=start(browser,['--headless=new','--no-first-run','--disable-background-networking','--disable-breakpad','--disable-crash-reporter','--disable-extensions','--disable-gpu','--disable-sync','--remote-debugging-pipe','--user-data-dir='+join(workspace,'profile'),'about:blank'],['ignore','ignore','pipe','pipe','pipe']);
  const requests=[],inspectorRequests=new Map();let handshakes=0,maxRowsFrame=0;
  const pending=new Map();let sequence=0,buffer='';
  let browserLogs='';chrome.stderr.on('data',b=>{browserLogs=(browserLogs+b.toString()).slice(-4096);});
  const fail=()=>{for(const p of pending.values()){clearTimeout(p.timer);p.reject(Error('Browser exited '+browserLogs));}pending.clear();};
  chrome.once('exit',fail);chrome.stdio[4].setEncoding('utf8');
  chrome.stdio[4].on('data',part=>{
    buffer+=part;let end;
    while((end=buffer.indexOf('\0'))>=0){
      const response=JSON.parse(buffer.slice(0,end));buffer=buffer.slice(end+1);
      if(response.method==='Network.webSocketHandshakeResponseReceived' && response.params.response.status===101)handshakes++;
      if(response.method==='Network.webSocketFrameSent' && response.params.response.opcode===1){
        const q=JSON.parse(response.params.response.payloadData);
        if(q.view&&response.sessionId===sessionId)requests.push(q.view);
        else if(q.view)inspectorRequests.get(response.sessionId)?.push(q);
      }
      if(response.method==='Network.webSocketFrameReceived' && response.params.response.opcode===1 && response.sessionId===sessionId && requests.at(-1)==='rows'){
        const payload=response.params.response.payloadData;
        const sample=JSON.parse(payload);if(Array.isArray(sample.rows)){
          assert(sample.rows.length<=48);maxRowsFrame=Math.max(maxRowsFrame,Buffer.byteLength(payload));
        }
      }
      const p=pending.get(response.id);if(!p)continue;
      pending.delete(response.id);clearTimeout(p.timer);
      if(response.error)p.reject(Error(response.error.message));else p.resolve(response.result);
    }
  });
  function command(method,params={},sessionId){
    const id=++sequence;return new Promise((resolve,reject)=>{
      const timer=setTimeout(()=>{pending.delete(id);reject(Error(method+' timed out'));},7000);
      pending.set(id,{resolve,reject,timer});chrome.stdio[3].write(JSON.stringify({id,method,params,sessionId})+'\0');
    });
  }
  closeBrowser=async()=>{
    if(chrome.exitCode!==null||chrome.signalCode!==null)return;
    const closed=once(chrome,'close').catch(()=>{});
    await command('Browser.close').catch(()=>{});
    await Promise.race([closed,sleep(2000,undefined,{ref:false})]);
  };
  const {targetId}=await command('Target.createTarget',{url:'about:blank'});
  const {sessionId}=await command('Target.attachToTarget',{targetId,flatten:true});
  await command('Network.enable',{},sessionId);
  if(process.env.CEL_OBSERVER_SCREENSHOT)await command('Emulation.setDeviceMetricsOverride',{width:1280,height:900,deviceScaleFactor:1,mobile:false},sessionId);
  await command('Page.navigate',{url},sessionId);
  async function evaluate(expression,session=sessionId,userGesture=false){
    const r=await command('Runtime.evaluate',{expression,returnByValue:true,userGesture},session);
    if(r.exceptionDetails)throw Error(r.exceptionDetails.exception?.description||r.exceptionDetails.text);
    return r.result.value;
  }
  async function popupTargets(){
    const {targetInfos}=await command('Target.getTargets');
    return targetInfos.filter(info=>info.type==='page' && /#actor=\d+$/.test(info.url));
  }
  async function openInspector(selector,opener=sessionId){
    const query="document.querySelector("+JSON.stringify(selector)+")";
    const id=await evaluate(query+".textContent",opener);
    await evaluate(query+".click()",opener,true);
    const target=await until(async()=>(await popupTargets()).find(info=>info.url.endsWith('#actor='+id)),'inspector for Actor '+id);
    const {sessionId:inspector}=await command('Target.attachToTarget',{targetId:target.targetId,flatten:true});
    inspectorRequests.set(inspector,[]);
    await command('Network.enable',{},inspector);
    await until(()=>evaluate("document.querySelector('#groups')?.textContent.includes('Actor ID')",inspector),'Actor detail '+id);
    assert.equal(await evaluate("document.querySelector('#tabs').hidden",inspector),true);
    return {id,targetId:target.targetId,sessionId:inspector};
  }
  await until(()=>evaluate("document.querySelector('#state')?.textContent==='已连接' && document.querySelectorAll('#groups fieldset').length===5"),'authenticated System view');
  assert.equal(handshakes,1);
  const headerLayout=`(()=>{
    const tabs=document.querySelector('#tabs'), state=document.querySelector('#state'), theme=document.querySelector('#theme');
    const bar=tabs.closest('.workspace-header');
    return bar.children.length===1 && bar.contains(theme) && document.querySelector('#heading').hidden
      && document.title==='cel Observer' && state.parentElement.nextElementSibling===theme
      && state.getBoundingClientRect().right<=theme.getBoundingClientRect().left
      && theme.getBoundingClientRect().right<=bar.getBoundingClientRect().right;
  })()`;
  assert(await evaluate(headerLayout),'theme follows connection status in the single navigation row');
  if(process.env.CEL_OBSERVER_SCREENSHOT){
    const screenshot=await command('Page.captureScreenshot',{format:'png',captureBeyondViewport:true},sessionId);
    writeFileSync(process.env.CEL_OBSERVER_SCREENSHOT,Buffer.from(screenshot.data,'base64'));
  }
  const click=id=>evaluate("document.getElementById("+JSON.stringify(id)+").click()");
  assert(await evaluate("!!document.querySelector('#tabs #crashdump[role=tab]') && !!document.querySelector('#tabs #shell[role=tab]')"));
  await click('shell');
  for (const [index, source] of [
    'twice: Fn<i64, i64> = fn (n: i64): i64 -> n * 2 end.',
    'twice(21).'
  ].entries()) {
    await evaluate(`(() => {
      const input = document.getElementById('shell-source');
      input.value = ${JSON.stringify(source)};
      input.dispatchEvent(new Event('input'));
    })()`);
    await until(()=>evaluate("!document.getElementById('shell-run').disabled"),'Shell ready');
    await click('shell-run');
    await until(()=>evaluate(`document.querySelectorAll('.shell-record').length === ${index+1}
      && !!document.querySelector('.shell-record').dataset.level`),'Shell response');
  }
  assert.match(await evaluate("document.querySelector('.shell-record .shell-out').textContent"),/\b42\b/);
  for(const [id,condition] of [
    ['load',"document.querySelectorAll('#charts canvas').length===7 && document.querySelectorAll('#body tr').length===48 && document.querySelector('.chart-legend').textContent.includes('总利用率')"],
    ['memory',"document.querySelectorAll('#charts canvas').length===2 && document.querySelector('#allocator-table')?.textContent.includes('待收回复') && document.querySelectorAll('#body tr').length>0"],
    ['applications',"document.querySelector('#groups')?.textContent.includes('累计重启') && document.querySelector('.tree-graph ul ul ul .tree-node')?.textContent.includes('Leaf')"],
    ['ports',"document.querySelector('#groups')?.textContent.includes('WebSocket')"],
    ['sockets',"document.querySelector('#head')?.textContent.includes('远端地址')"],
    ['trace',"document.querySelector('#groups')?.textContent.includes('已停止')"],
    ['actors',"document.querySelectorAll('#body tr').length>0 && !!document.querySelector('#body button')"]]){
    await click(id);await until(()=>evaluate(condition),id+' live data');
    assert.equal(requests.at(-1),id==='applications'?'tree':id);
    if(id==='memory'){
      await evaluate("document.querySelector('#actions button').click()");
      await until(()=>evaluate("!document.querySelector('#report').hidden && document.querySelector('#report').textContent.length>0"),'allocator report');
    }
    if(id==='applications'){
      const leaf=await openInspector('.tree-graph ul ul ul button');
      assert(await evaluate("document.querySelector('#groups').textContent.includes('Leaf')",leaf.sessionId));
      await command('Target.closeTarget',{targetId:leaf.targetId});
      await command('Page.bringToFront',{},sessionId);
      await until(()=>evaluate("!!document.querySelector('.tree-graph ul ul ul button')"),'return to supervision tree');
      await evaluate("document.querySelectorAll('#actions button')[1].click()");
      await until(()=>evaluate("document.querySelector('#body')?.textContent.includes('Leaf')"),'supervision list');
      await evaluate("document.querySelectorAll('#actions button')[2].click()");
      await until(()=>evaluate("document.querySelector('#body')?.textContent.includes('main')"),'packaged entry module');
    }
    if(id==='trace'){
      await evaluate("document.querySelector('#actions button').click()");
      await until(()=>evaluate("document.querySelector('#groups')?.textContent.includes('采集中')"),'trace started');
      await evaluate("document.querySelector('#actions button').click()");
      await until(()=>evaluate("document.querySelector('#groups')?.textContent.includes('已停止')"),'trace stopped');
    }
  }
  await evaluate("(()=>{const input=document.querySelector('#search-box');input.value='Leaf';input.dispatchEvent(new Event('input'));})()");
  await until(()=>evaluate("document.querySelectorAll('#body tr').length===1 && document.querySelector('#body tr').textContent.includes('main::Leaf')"),'Actor type filter');
  const leaf=await openInspector('#body button');
  for(const [index,text] of [[1,'消息'],[2,'字典'],[3,'函数'],[4,'total']]){
    await evaluate("document.querySelectorAll('#detail-tabs button')["+index+"].click()",leaf.sessionId);
    await until(()=>evaluate("document.querySelector("+JSON.stringify(index===3?'#head':'#extra')+")?.textContent.includes("+JSON.stringify(text)+")",leaf.sessionId),'inspector detail tab '+index);
    assert.equal(await evaluate("document.querySelector('#grid').hidden",leaf.sessionId),index!==3);
  }
  await evaluate("document.querySelector('#detail-tabs button').click()",leaf.sessionId);
  const supervisor='.groups fieldset:nth-child(2) .link-btn';
  await until(()=>evaluate("!!document.querySelector("+JSON.stringify(supervisor)+")",leaf.sessionId),'related supervisor');
  const branch=await openInspector(supervisor,leaf.sessionId);
  assert.notEqual(leaf.targetId,branch.targetId);
  const windows=await Promise.all([targetId,leaf.targetId,branch.targetId]
    .map(targetId=>command('Browser.getWindowForTarget',{targetId})));
  assert.equal(new Set(windows.map(window=>window.windowId)).size,3,'inspectors are separate browser windows');
  // Headless Chrome can occlude window targets that would be visible on different monitors.
  for(const popup of [leaf,branch]){
    await evaluate("Object.defineProperty(document,'hidden',{configurable:true,value:false});document.dispatchEvent(new Event('visibilitychange'))",popup.sessionId);
  }
  for(const popup of [leaf,branch]){
    await until(()=>inspectorRequests.get(popup.sessionId).filter(q=>q.section==='overview').length>=2,'parallel sampling for Actor '+popup.id);
    assert(inspectorRequests.get(popup.sessionId).every(q=>q.view==='detail'&&q.actor===popup.id&&q.section));
  }
  await evaluate("document.querySelector("+JSON.stringify(supervisor)+").click()",leaf.sessionId,true);
  assert.equal((await popupTargets()).length,2,'reopening an Actor reuses its window');
  await evaluate("document.getElementById('pause').click()",leaf.sessionId);
  await sleep(300);
  const pausedMark=inspectorRequests.get(leaf.sessionId).length,liveMark=inspectorRequests.get(branch.sessionId).length;
  await until(()=>inspectorRequests.get(branch.sessionId).length>liveMark,'other inspector continues reading');
  assert.equal(inspectorRequests.get(leaf.sessionId).length,pausedMark,'inspector pauses independently');
  for(const popup of [leaf,branch])await command('Target.closeTarget',{targetId:popup.targetId});
  await command('Page.bringToFront',{},sessionId);
  assert(await evaluate("document.querySelector('#search-box')?.value==='Leaf' && document.querySelectorAll('#body tr').length===1"),'main page retains filtered Actor list');
  await click('load');
  await until(()=>evaluate("document.querySelectorAll('#charts canvas').length>=6"),'load charts');
  const viewport=await evaluate('({width:innerWidth,height:innerHeight,deviceScaleFactor:devicePixelRatio,mobile:false})');
  await command('Emulation.setDeviceMetricsOverride',{...viewport,width:360},sessionId);
  await until(()=>evaluate('innerWidth===360'),'narrow Observer viewport');
  assert(await evaluate(headerLayout),'connection and theme still fit at narrow width');
  assert(await evaluate(`(()=>{
    const legend=document.querySelector('.scheduler-legend'), workers=legend.querySelectorAll('.worker-legend');
    const first=workers[0], last=workers[workers.length-1];
    return workers.length===${schedulers}
      && Array.from(workers).every(worker=>{
        const usage=worker.querySelector('strong'), label=worker.querySelector('.scheduler-legend-label');
        return usage.getBoundingClientRect().bottom<=label.getBoundingClientRect().top
          && label.querySelector('.swatch') && /^#\\d+$/.test(label.textContent);
      })
      && last.offsetTop>first.offsetTop && legend.scrollWidth===legend.clientWidth;
  })()`),'each worker stacks its usage over the colored ID and the legend wraps without horizontal overflow');
  await command('Emulation.setDeviceMetricsOverride',viewport,sessionId);
  const mark=requests.length;await sleep(2300);
  assert(requests.length>mark && requests.slice(mark).every(v=>v==='load'),'only the visible tab may poll');
  if(process.platform==='win32'||process.platform==='linux'){
    assert(await evaluate("Array.from(document.querySelectorAll('#body tr')).some(tr=>tr.cells[3]?.textContent.includes('%'))"),'live worker CPU from two samples');
  }
  const schedulerCount=()=>evaluate("chartState.get('scheduler').series.length-1");
  const schedulerTotal=()=>evaluate("chartState.get('scheduler').samples.at(-1).values.get('scheduler-total')");
  assert.equal(await schedulerCount(),schedulers,'chart includes workers on later table pages');
  if(process.platform==='win32'||process.platform==='linux'){
    assert(await evaluate(`(()=>{
      const chart=chartState.get('scheduler'), values=chart.samples.at(-1).values;
      const total=values.get('scheduler-total');
      const rates=chart.series.slice(1).map(([key])=>values.get(key));
      const average=rates.reduce((sum,rate)=>sum+rate,0)/rates.length;
      return rates.every(rate=>Number.isFinite(rate)&&rate>=0&&rate<=100)
        &&Number.isFinite(total)&&Math.abs(total-average)<0.1;
    })()`),'total is the average utilization across all schedulers');
  }
  await evaluate("document.querySelectorAll('.worker-legend').item("+(schedulers-1)+").click()");
  assert(await evaluate("chartState.get('scheduler-thread').samples===chartState.get('scheduler').samples"
    +" && chartState.get('scheduler-thread').series[0][0]==='worker-"+(schedulers-1)+"'"),
    'individual scheduler chart reuses full sampled history');
  assert(await evaluate(`(()=>{
    const overview=chartState.get('scheduler'), thread=chartState.get('scheduler-thread');
    const id=thread.series[0][0];
    const busy={maximum:63,values:new Map([[id,1.2]])};
    const quiet={maximum:3.4,values:new Map([[id,0.8]])};
    const scale=(chart,samples)=>chartScale({...chart,samples}).top;
    return scale(overview,[quiet])===5 && scale(overview,[busy,quiet])===80
      && scale(overview,[{maximum:99}])===100 && scale(overview,[{maximum:0}])===1
      && scale(thread,[busy,quiet])===2 && scale(thread,[quiet])===1;
  })()`),'scheduler axes fit the visible history and a selected thread uses only its own readings');
  await click('next');
  await until(()=>evaluate("document.querySelector('#page').textContent.includes('第 2 页') && document.querySelector('#body tr')?.cells[0].textContent==='48'"),'scheduler table second page');
  assert.equal(await schedulerCount(),schedulers);
  if(process.platform==='win32'||process.platform==='linux')assert(Number.isFinite(await schedulerTotal()),'total does not reset across scheduler table pages');
  await evaluate("document.querySelectorAll('.worker-legend').item("+(schedulers-1)+").click()");
  assert(!await evaluate("chartState.has('scheduler-thread')"));
  await evaluate("document.querySelector('#tables').click()");
  const browse="Array.from(document.querySelectorAll('#body button')).find(b=>b.textContent==='查看行')";
  await until(()=>evaluate("Number(document.querySelector('#body tr')?.cells[3]?.textContent.replaceAll(',',''))==="+rowCount+" && !!"+browse),'populated shared table',90000);
  await evaluate(browse+".click()");
  await until(()=>evaluate("document.querySelectorAll('#body tr').length===48 && !document.querySelector('#next').disabled"),'first row page');
  const started=performance.now();
  await evaluate("document.querySelector('#next').click()");
  await until(()=>evaluate("document.querySelector('#page').textContent.includes('第 2 页')"),'next page');
  const latency=performance.now()-started;
  await evaluate("document.querySelector('#prev').click()");
  await until(()=>evaluate("document.querySelector('#page').textContent.includes('第 1 页')"),'previous page');
  await evaluate("document.querySelector('#pause').click()");
  assert.equal(await evaluate("document.querySelector('#pause').textContent"),'继续');
  await sleep(400);const markPause=requests.length;await sleep(1250);assert.equal(requests.length,markPause,'pause suppresses samples');
  assert.equal(await evaluate('location.hash'),'');
  // Simulate the browser visibility transition and exercise the real socket close/reconnect.
  await evaluate("Object.defineProperty(document,'hidden',{configurable:true,value:true});document.dispatchEvent(new Event('visibilitychange'))");
  await until(()=>evaluate("document.querySelector('#state').textContent==='后台暂停'"),'background disconnect');
  const hiddenMark=requests.length;await sleep(1100);assert.equal(requests.length,hiddenMark);
  await evaluate("delete document.hidden;document.dispatchEvent(new Event('visibilitychange'))");
  await until(()=>evaluate("document.querySelector('#state').textContent==='已连接'"),'foreground reconnect');
  assert.equal(requests.length,hiddenMark,'paused tab stays paused after reconnect');
  assert(maxRowsFrame>0 && maxRowsFrame<32768,'bounded table row response for fixed-size fixture');
  await click('actors');
  await until(()=>evaluate("!!document.querySelector('#body button')"),'Actor list for opener-close test');
  const detached=await openInspector('#body button');
  const beforeClose=inspectorRequests.get(detached.sessionId).length;
  await command('Target.closeTarget',{targetId});
  await until(()=>inspectorRequests.get(detached.sessionId).length>beforeClose,'inspector continues after the main page closes');
  console.log(`Packaged Observer: HTTP 101, interactive Cel Shell, live views and independent Actor windows; table rows=${rowCount}, DOM rows=48; largest table page frame=${maxRowsFrame} bytes; next page observed in ${Math.round(latency)} ms.`);
} finally {
  if(closeBrowser)await closeBrowser();
  for(const proc of children.reverse()){
    if(proc.exitCode===null&&proc.signalCode===null){
      const closed=once(proc,'close').catch(()=>{});proc.kill();await closed;
    }
  }
  if(dirname(workspace)===scratch)await rm(workspace,{recursive:true,force:true,maxRetries:12,retryDelay:200});
}
