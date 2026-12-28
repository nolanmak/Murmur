const test=require('node:test'),assert=require('node:assert/strict'),fs=require('node:fs'),vm=require('node:vm'),path=require('node:path');
const nothing=new Proxy(function(){},{get:(_,k)=>(k===Symbol.toPrimitive?()=>'':nothing),set:()=>true,apply:()=>nothing,construct:()=>nothing});
const ctx=vm.createContext({document:nothing,window:{location:{search:''}},localStorage:{getItem:()=>null},URLSearchParams,Date,Intl,Set,Map,setInterval(){},clearInterval(){},setTimeout(){},clearTimeout(){},fetch:nothing,WebSocket:nothing});
vm.runInContext(fs.readFileSync(path.join(__dirname,'../../ui/app.js'),'utf8'),ctx);
const work=(extra)=>({enabled:true,paused:false,runs:[],waiting:[],...extra});
const run=(meeting_id,phase,completed=0,total=0)=>({meeting_id,phase,completed,total});
// The functions live in another realm, so compare their values as JSON.
const meeting=(w,id)=>JSON.parse(JSON.stringify(ctx.localWorkFor(w,id)));

test('a meeting shows each stage of its on-device summary',()=>{
  const at=(phase,...n)=>meeting(work({runs:[run('a',phase,...n)]}),'a');
  assert.deepEqual(at('queued'),{text:'Waiting for the model on this Mac. One summary is made at a time.',completed:0,total:0});
  assert.deepEqual(at('loading'),{text:'Loading the model on this Mac.',completed:0,total:0});
  assert.deepEqual(at('summarizing',12,32),{text:'Summarizing on this Mac.',completed:12,total:32});
  // A title or a document: one call, so there is nothing to count.
  assert.deepEqual(at('summarizing'),{text:'Working on this Mac.',completed:0,total:0});
  assert.deepEqual(at('releasing'),{text:'Finished. Giving the model’s memory back.',completed:0,total:0});
});
test('a waiting meeting shows its place in line, and what it waits for',()=>{
  const line=work({runs:[run('z','summarizing',1,4)],waiting:['a','b']});
  assert.equal(meeting(line,'a').text,'Summary queued on this Mac: 1 ahead of it.');
  assert.equal(meeting(line,'b').text,'Summary queued on this Mac: 2 ahead of it.');
  assert.equal(meeting(work({waiting:['a']}),'a').text,'Summary queued on this Mac: next in line.');
  assert.equal(meeting(work({waiting:['a'],paused:true}),'a').text,'Summary queued on this Mac: next in line. It waits until the recording ends.');
  assert.equal(meeting(line,'other'),null);
  assert.equal(meeting({enabled:false,paused:false,runs:[],waiting:[]},'a'),null);
});
test('settings sum up the line without naming a meeting',()=>{
  const say=w=>ctx.localWorkSummary(w);
  assert.equal(say(work()),'No on-device summary is running or waiting.');
  assert.equal(say(work({runs:[run('a','summarizing',12,32)],waiting:['b','c']})),'Summarizing on this Mac: 12 of 32 steps. 2 meetings waiting.');
  assert.equal(say(work({runs:[run('a','loading')],waiting:['b']})),'Loading the model on this Mac. 1 meeting waiting.');
  assert.equal(say(work({waiting:['b'],paused:true})),'Paused while a recording runs. 1 meeting waiting.');
  assert.equal(say({enabled:false,paused:false,runs:[],waiting:[]}),'');
});
