const test=require('node:test'),assert=require('node:assert/strict'),fs=require('node:fs'),vm=require('node:vm'),path=require('node:path');
function rig(api, summary=false) {
 class Node {
  constructor(tag){this.tagName=tag;this.children=[];this.listeners={};this.hidden=false;this.disabled=false;this.value='';this.isConnected=true;}
  appendChild(n){this.children.push(n);return n;}get firstChild(){return this.children[0];}removeChild(n){this.children.splice(this.children.indexOf(n),1);}
  get textContent(){return(this.own||'')+this.children.map(n=>n.textContent).join('');}set textContent(s){this.own=String(s);this.children=[];}
  addEventListener(k,f){this.listeners[k]=f;}setAttribute(k,v){this[k]=v;}focus(){this.focused=true;}
 }
 const timers=[],ctx=vm.createContext({document:{createElement:t=>new Node(t)},setTimeout:f=>timers.push(f)});
 vm.runInContext(fs.readFileSync(path.join(__dirname,'../../ui/models.js'),'utf8'),ctx);
 const root=ctx.FOTWModels.mount(new Node('div'),api,summary);
 const all=(n=root)=>[n,...n.children.flatMap(all)];
 const node=id=>all().find(n=>n.id===id);
 return {root,node,timers};
}
const job=(phase='idle',running=false,id=0)=>({id:String(id),model:running?'small.en':null,phase,bytes:0,total:100,worker_running:running,message:null});
const state=j=>({models:[{name:'small.en',description:'English-only',bytes:487614201,sha256:'a'.repeat(64),revision:'b'.repeat(40),license:'MIT',license_url:'https://example.test/license',present:false}],job:j||job()});
const settle=async()=>{for(let i=0;i<8;i++)await Promise.resolve();};
test('summary setup previews the full pinned package and downloads only by explicit action',async()=>{
 const calls=[],h=rig(async(url,options)=>{
  calls.push([url,options]);
  return {...state(),summary_models:[{model_id:'fixture',bundle_sha256:'a'.repeat(64),model:'Fixture',quantization:'Q8_0',
   model_license:'Apache-2.0',runtime_version:'b11946',runtime_license:'MIT',sources:['https://example.test/pinned'],
   download_bytes:25000000000,required_free_bytes:28000000000,destination:'/owned/package'}]};
 },true);
 await settle();
 assert.equal(calls.length,1);
 const metadata=h.node('summary-model-metadata').textContent;
 for (const part of ['Fixture','Q8_0','Apache-2.0','b11946','MIT','https://example.test/pinned','25000000000','28000000000','/owned/package'])
  assert.ok(metadata.includes(part),part);
 assert.equal(h.node('summary-model-import').hidden,true);
 h.node('summary-model-choice').listeners.change();assert.equal(calls.length,1);
 await h.node('summary-model-download').listeners.click();
 assert.deepEqual(JSON.parse(calls.at(-1)[1].body),{source:'summary_download',model:'fixture',bundle_sha256:'a'.repeat(64)});
});
test('reading catalog and choosing a tier never starts a download; explicit actions show pinned metadata',async()=>{
 const calls=[],h=rig(async(url,options)=>{calls.push([url,options]);return state();});await settle();
 assert.equal(calls.length,1);assert.equal(calls[0][0],'/api/models');assert.equal(calls[0][1],undefined);
 assert.match(h.root.textContent,/MIT/);assert.match(h.root.textContent,/487614201/);assert.match(h.root.textContent,/a{64}/);
 assert.equal(h.node('model-download').disabled,false);
 h.node('model-choice').listeners.change();assert.equal(calls.length,1);
});
test('cancel uses current job identity and retains retry exclusion until owned work exits',async()=>{
 const calls=[];let current=state(job('transferring',true,7));
 const h=rig(async(url,options)=>{calls.push([url,options]);if(url.endsWith('/cancel'))current=state(job('stopping',true,7));return current;});await settle();
 assert.equal(h.node('model-download').disabled,true);assert.equal(h.node('model-import').disabled,true);
 const cancellation=h.node('model-cancel').listeners.click();
 assert.match(h.node('model-status').textContent,/Requesting cancellation/);
 await cancellation;assert.deepEqual(JSON.parse(calls.at(-1)[1].body),{job_id:'7'});
 assert.equal(h.node('model-download').disabled,true);assert.equal(h.node('model-cancel').disabled,true);assert.match(h.node('model-status').textContent,/Waiting/);
 current=state(job('cancelled',false,7));await h.node('model-refresh').listeners.click();assert.equal(h.node('model-download').disabled,false);
});
test('imports preserve path drafts, setup completion never saves or selects a speech policy',async()=>{
 const calls=[];let current=state();const h=rig(async(url,options)=>{calls.push([url,options]);return current;});await settle();
 h.node('model-import-path').value='/draft/cache.bin';current=state(job('verified',false,9));
 await h.node('model-import').listeners.click();const sent=JSON.parse(calls.at(-1)[1].body);
 assert.deepEqual(sent,{source:'import',model:'small.en',path:'/draft/cache.bin'});assert.equal(h.node('model-import-path').value,'/draft/cache.bin');
 assert.match(h.node('model-status').textContent,/native|Start/);assert.ok(calls.every(([url])=>url.startsWith('/api/models')));
});
test('unconfirmed requests require refresh before another action and unavailable control hides the panel',async()=>{
 let broken=false;const h=rig(async()=>{if(broken)throw Object.assign(new Error('unavailable'),{status:500});return state();});await settle();
 broken=true;await h.node('model-download').listeners.click();assert.equal(h.node('model-download').disabled,true);assert.match(h.node('model-status').textContent,/Refresh/);
 const missing=rig(async()=>{throw {status:404};});await settle();assert.equal(missing.root.hidden,true);
});

test('a late status response cannot replace a newly accepted job or permit duplicate actions',async()=>{
 let stale,finish,calls=0;
 const h=rig(async(url,options)=>{calls++;if(calls===1)return state();if(!options)return new Promise(r=>stale=r);return new Promise(r=>finish=r);});await settle();
 const refresh=h.node('model-refresh').listeners.click();
 const install=h.node('model-download').listeners.click();await h.node('model-import').listeners.click();assert.equal(calls,3);
 finish(state(job('transferring',true,9)));await install;
 stale(state());await refresh;
 assert.equal(h.node('model-download').disabled,true);assert.equal(h.node('model-cancel').hidden,false);
});
test('navigation fences late responses and prevents detached polling',async()=>{
 let reply,calls=0;const h=rig(async()=>{calls++;return new Promise(r=>reply=r);});h.root.isConnected=false;
 reply(state(job('transferring',true,1)));await settle();assert.equal(h.timers.length,0);assert.equal(calls,1);
});
const GiB=2**30;
const pack=(id,gb,extra)=>({model_id:id,bundle_sha256:'a'.repeat(64),model:id,quantization:'Q8_0',model_license:'Apache-2.0',runtime_version:'b1',runtime_license:'MIT',sources:['https://example.test/pinned'],
 download_bytes:gb*GiB,required_free_bytes:(gb+3)*GiB,destination:'/owned/'+id,installed:false,fit:'estimated',required_memory_bytes:(gb+2)*GiB,context_tokens:16384,output_tokens:8192,...extra});
const host={physical_bytes:24*GiB,available_bytes:9.5*GiB,budget_bytes:7*GiB,disk_bytes:120*GiB,macos_version:'15.5',refusal:null,recommended:null};
const summaryRig=async(models,summary_host)=>{const calls=[];const h=rig(async(url,options)=>{calls.push([url,options]);return {...state(),summary_models:models,summary_host};},true);await settle();return {...h,calls};};
test('summary setup says plainly that no model is recommended and shows this Mac',async()=>{
 const h=await summaryRig([pack('small',1),pack('big',20,{fit:'too_large'})],host);
 const said=h.node('summary-model-host').textContent;
 assert.match(said,/No on-device model has passed Murmur’s quality checks yet, so none is recommended/);
 assert.match(said,/24 GB of memory/);assert.match(said,/9\.5 GB free now/);assert.match(said,/up to 7 GB for a model/);assert.match(said,/120 GB of free disk space/);assert.match(said,/macOS 15\.5/);
 const options=h.node('summary-model-choice').children.map(o=>o.textContent);
 assert.match(options[0],/small.*1 GB.*may fit \(estimated\)/);
 assert.match(options[1],/big.*20 GB.*too large for this Mac/);
 assert.doesNotMatch(h.root.textContent,/verified on this Mac/i,'an estimate is never called more than that');
 assert.doesNotMatch(options.join(),/recommended/);
});
test('a model that cannot run here says why and cannot be downloaded',async()=>{
 const h=await summaryRig([pack('small',1),pack('big',20,{fit:'too_large'}),pack('later',5,{fit:'not_now'}),pack('disk',4,{fit:'no_disk_space'})],host);
 const pick=id=>{h.node('summary-model-choice').value=id;h.node('summary-model-choice').listeners.change();return h.node('summary-model-fit').textContent;};
 assert.match(pick('small'),/Estimated to fit: needs about 3 GB of memory\. Not tested on this Mac/);
 assert.equal(h.node('summary-model-download').disabled,false);
 assert.match(pick('big'),/needs about 22 GB of memory, more than this Mac can give a model/);
 assert.equal(h.node('summary-model-download').disabled,true);
 // Memory can be freed later, so the download itself is still fine.
 assert.match(pick('later'),/needs about 7 GB.*Close other apps/);
 assert.equal(h.node('summary-model-download').disabled,false);
 assert.match(pick('disk'),/needs 7 GB of free disk space/);
 assert.equal(h.node('summary-model-download').disabled,true);
});
test('installed is not called ready, and the command that selects it is shown',async()=>{
 const h=await summaryRig([pack('small',1,{installed:true})],{...host,recommended:'small'});
 assert.match(h.node('summary-model-choice').children[0].textContent,/installed/);
 assert.match(h.node('summary-model-choice').children[0].textContent,/recommended/);
 assert.match(h.node('summary-model-host').textContent,/small is recommended for this Mac/);
 assert.match(h.node('summary-model-fit').textContent,/Installed, not loaded\. A model is loaded for each summary and released afterwards\. To use it, run: fotwd engine local --model small/);
 assert.equal(h.node('summary-model-download').disabled,true);
});
test('a Mac under memory pressure or of the wrong kind says so',async()=>{
 const h=await summaryRig([pack('small',1,{fit:'unknown'})],{...host,budget_bytes:null,refusal:'memory pressure is elevated'});
 assert.match(h.node('summary-model-host').textContent,/memory pressure is elevated/);
 assert.match(h.node('summary-model-fit').textContent,/cannot be judged now/);
});
