const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');
function harness(notes) {
  class Element {
    constructor(tag) { this.tagName=tag; this.children=[]; this.listeners={}; this.scrollHeight=1000;this.clientHeight=100;this.scrollTop=10;this.dataset={};this.classList={add(){},toggle(){}}; }
    get firstChild(){return this.children[0];} get childElementCount(){return this.children.length;}
    get textContent(){return (this.ownText||'')+this.children.map(c=>c.textContent).join('');}
    set textContent(t){this.ownText=String(t);this.children=[];}
    appendChild(n){n.parent=this;this.children.push(n);return n;}
    insertBefore(n,ref){if(n.parent)n.parent.removeChild(n);const i=ref?this.children.indexOf(ref):this.children.length;this.children.splice(i,0,n);n.parent=this;return n;}
    removeChild(n){this.children.splice(this.children.indexOf(n),1);n.parent=null;}
    remove(){this.parent?.removeChild(this);}
    replaceWith(n){let p=this.parent,i=p.children.indexOf(this);p.children[i]=n;n.parent=p;}
    addEventListener(k,f){this.listeners[k]=f;} setAttribute(k,v){this[k]=v;}
  }
  const root=new Element('body');
  const nodes=new Map(['list','search','detail','status','record','record-objection','live','elapsed','consent','consent-label','recording','recording-limit','recording-failure','experimental-processing','return-live','capture-health','speech-health'].map(id=>{let n=root.appendChild(new Element('div'));n.id=id;return [id,n];}));
  const all=(n=root)=>[n,...n.children.flatMap(all)];
  const document={createElement:t=>new Element(t),getElementById:id=>all().find(n=>n.id===id)||null};
  const windowEvents = new Map();
  const window = {
    location: {search:''},
    addEventListener(name, listener) { windowEvents.set(name, listener); },
    removeEventListener(name, listener) {
      if (windowEvents.get(name) === listener) windowEvents.delete(name);
    },
  };
  const ctx=vm.createContext({FOTWNotes:notes,document,Date,Intl,Set,Map,URLSearchParams,window,localStorage:{getItem:()=>null},setInterval:()=>1,clearInterval(){},setTimeout(){},XMLSerializer:class {serializeToString(n){return n.textContent;}}});
  vm.runInContext(fs.readFileSync(path.join(__dirname,'../../ui/app.js'),'utf8'),ctx);
  const run=s=>vm.runInContext(s,ctx);
  return {ctx,run,document,nodes,all,windowEvents,old(n=2){let detail=nodes.get('detail');while(detail.firstChild)detail.removeChild(detail.firstChild);let body=detail.appendChild(new Element('div'));body.id='segments';for(let i=0;i<n;i++){let row=body.appendChild(new Element('p'));row.textContent='old '+i;}return body;}};
}
const d=(idx,start_ms,text='words',channel='system',meeting_id='B')=>({idx,start_ms,end_ms:start_ms+1000,text,channel,meeting_id,is_final:true});
function start(h,id='B'){h.ctx.renderRecording({state:'recording',session_id:id,started_at_ms:1000});h.ctx.showLive();}
test('old meeting is immutable during live finals, partials, and row trimming; hidden finals are retained',()=>{
 const h=harness();start(h);const old=h.old(205),before=old.textContent;
 h.ctx.appendDeltas([d(0,17000),{...d(-1,18000),is_final:false},{...d(-1,18000,''),is_final:false}]);
 assert.equal(old.textContent,before);assert.equal(old.children.length,205);assert.equal(h.nodes.get('detail').scrollTop,10);
 h.ctx.showLive();assert.match(h.ctx.livePayload().text,/words/);
});
test('one speech origin, stable chronological copy, and original offsets survive late finals',()=>{
 const h=harness();start(h);h.ctx.appendDeltas([d(0,19000,'later'),d(1,17000,'first','mic'),d(2,36000,'last')]);
 const payload=h.ctx.livePayload();assert.match(payload.text,/\[00:00:00 \| 7:00:18 PM EST\] me: first/);assert.match(payload.text,/\[00:00:02 \| 7:00:20 PM EST\] them: later/);assert.match(payload.text,/\[00:00:19 \| 7:00:37 PM EST\] them: last/);assert.ok(payload.text.indexOf('first')<payload.text.indexOf('later'));
 assert.deepEqual(JSON.parse(h.run('JSON.stringify(liveSegments.map(s=>s.start_ms))')),[17000,19000,36000]);
 assert.match(h.document.getElementById('segments').textContent,/00:00:00 \| 7:00:18 PM ESTmefirst/);
});
test('navigation does not reset the live buffer; stale sessions and repeated finals do not mix',()=>{
 const h=harness();start(h);h.ctx.appendDeltas([d(0,17000,'once'),d(0,17000,'once')]);h.old();h.ctx.appendDeltas([d(1,36000,'hidden')]);h.ctx.showLive();
 assert.equal((h.ctx.livePayload().text.match(/once/g)||[]).length,1);assert.match(h.ctx.livePayload().text,/hidden/);
 start(h,'C');h.ctx.appendDeltas([d(2,40000,'stale'),d(0,3000,'new','mic','C')]);assert.doesNotMatch(h.ctx.livePayload().text,/stale|hidden|once/);assert.match(h.ctx.livePayload().text,/\[00:00:00 \| 7:00:04 PM EST\] me: new/);
});
test('complete copy survives DOM cap and no mounted transcript; partials never establish zero',()=>{
 const h=harness();start(h);h.ctx.appendDeltas([{...d(-1,1000,'partial'),is_final:false}]);assert.doesNotMatch(h.ctx.livePayload().text,/partial/);
 h.ctx.clear(h.nodes.get('detail'));h.ctx.appendDeltas(Array.from({length:205},(_,i)=>d(i,17000+i*1000,'line'+i)));
 h.ctx.showLive();assert.equal(h.document.getElementById('segments').children.length,200);assert.match(h.ctx.livePayload().text,/\[00:00:00 \| 7:00:18 PM EST\] them: line0\n/);assert.match(h.ctx.livePayload().text,/line204/);
});
test('saved copy rebases both channels and leaves canonical input untouched',()=>{
 const h=harness(),segments=[d(0,36000,'later'),d(1,17000,'first','mic')];const before=JSON.stringify(segments);
 const payload=h.ctx.storedTranscriptPayload({meeting:{title:'Saved',started_at_ms:1000},segments});
 assert.match(payload.text,/\[00:00:00 \| 7:00:18 PM EST\] me: first/);assert.match(payload.text,/\[00:00:19 \| 7:00:37 PM EST\] them: later/);assert.equal(JSON.stringify(segments),before);
});

test('live rows and copy acquire the capture clock during finishing and retain it after idle',()=>{
 const h=harness();h.ctx.refreshLibrary=()=>{};
 h.ctx.renderRecording({state:'starting',session_id:'B'});
 h.ctx.showLive();
 h.ctx.appendDeltas([d(0,17000,'first')]);
 assert.equal(h.document.getElementById('segments').children[0].children[0].textContent,'00:00:00');
 h.ctx.renderRecording({state:'finishing',session_id:'B',started_at_ms:Date.parse('2026-07-14T14:05:12Z')});
 h.ctx.renderRecording({state:'idle'});
 assert.equal(h.document.getElementById('segments').children[0].children[0].textContent,'00:00:00 | 10:05:29 AM EDT');
 assert.match(h.ctx.livePayload().text,/\[00:00:00 \| 10:05:29 AM EDT\] them: first/);
});

test('late saved-meeting responses cannot replace a newer selection or the live pane',async()=>{
 const h=harness();let finish;h.ctx.api=()=>new Promise(resolve=>finish=resolve);
 h.ctx.renderDetail=detail=>{h.nodes.get('detail').textContent=detail.meeting.id;};
 const pending=h.ctx.openMeeting('old');h.ctx.showLive();finish({meeting:{id:'old'}});await pending;
 assert.ok(h.document.getElementById('live-pane'));
});
test('only the matching persisted capture can replace its live view, including a late status poll',()=>{
 const h=harness();start(h);const opened=[];h.ctx.openMeeting=id=>opened.push(id);h.ctx.refreshLibrary=()=>{};
 h.ctx.renderRecording({state:'finishing',session_id:'B',elapsed_ms:5000});
 h.ctx.handleStreamFrame({kind:'meeting_ready',reason:'persisted',session_id:'A',meeting_id:'saved-A'});
 h.ctx.renderRecording({state:'idle'});assert.deepEqual(opened,[]);
 assert.doesNotMatch(h.nodes.get('status').textContent,/^Saved/);
 h.ctx.handleStreamFrame({kind:'meeting_ready',reason:'persisted',session_id:'B',meeting_id:'saved-B'});assert.deepEqual(opened,['saved-B']);
 assert.match(h.nodes.get('status').textContent,/^Saved/);
 h.old();h.ctx.handleStreamFrame({kind:'meeting_ready',reason:'persisted',session_id:'B',meeting_id:'saved-B'});assert.equal(opened.length,1);
});
test('snapshot merges newer socket finals, retains full origin, and ignores responses from old sessions',async()=>{
 const h=harness();start(h);await Promise.resolve();let reply;h.ctx.api=()=>new Promise(resolve=>reply=resolve);
 const pending=h.ctx.recoverLiveHistory();h.ctx.appendDeltas([d(2,36000,'socket')]);
 reply({session_id:'B',deltas:[d(1,19000,'snapshot')],speech_origin_ms:17000,truncated:true});await pending;
 assert.match(h.ctx.livePayload().text,/\[00:00:02 \| 7:00:20 PM EST\] them: snapshot/);assert.match(h.ctx.livePayload().text,/\[00:00:19 \| 7:00:37 PM EST\] them: socket/);
 assert.match(h.document.getElementById('live-history').textContent,/unavailable/);
 const stale=h.ctx.recoverLiveHistory();const oldReply=reply;start(h,'C');oldReply({session_id:'B',deltas:[d(0,0,'stale')],speech_origin_ms:0,truncated:false});await stale;
 assert.doesNotMatch(h.ctx.livePayload().text,/stale/);
});
test('autoscroll follows only a reader already at the bottom',()=>{
 const h=harness();start(h);h.nodes.get('detail').scrollTop=900;h.ctx.appendDeltas([d(0,17000)]);assert.equal(h.nodes.get('detail').scrollTop,1000);
 h.nodes.get('detail').scrollTop=20;h.ctx.appendDeltas([d(1,20000)]);assert.equal(h.nodes.get('detail').scrollTop,20);
});
test('late replay finals do not retract a newer partial; partials do not commit an origin',()=>{
 const h=harness();start(h);h.ctx.appendDeltas([{...d(-1,40000,'still talking'),is_final:false},d(0,17000,'old final')]);
 assert.match(h.document.getElementById('segments').textContent,/still talking/);assert.doesNotMatch(h.ctx.livePayload().text,/still talking/);
 h.ctx.appendDeltas([{...d(-1,40000,''),is_final:false}]);assert.doesNotMatch(h.document.getElementById('segments').textContent,/still talking/);
});

test('empty transcripts and partials have no committed speech origin; ties remain stable',()=>{
 const h=harness();start(h);assert.equal(h.run('speechOrigin(liveSegments)'),null);
 h.ctx.appendDeltas([{...d(-1,1000,'uncommitted'),is_final:false}]);assert.match(h.document.getElementById('segments').textContent,/…/);
 h.ctx.appendDeltas([d(2,17000,'third'),d(0,17000,'first'),d(1,17000,'second')]);
 assert.ok(h.ctx.livePayload().text.indexOf('first')<h.ctx.livePayload().text.indexOf('second'));
 assert.ok(h.ctx.livePayload().text.indexOf('second')<h.ctx.livePayload().text.indexOf('third'));
});

test('saved handoff cannot steal a user navigation that is still loading',async()=>{
 const h=harness();start(h);let reply;h.ctx.api=()=>new Promise(resolve=>reply=resolve);h.ctx.refreshLibrary=()=>{};
 const pending=h.ctx.openMeeting('chosen-old');h.ctx.renderDetail=d=>{h.nodes.get('detail').textContent=d.meeting.id;};
 h.ctx.renderRecording({state:'idle'});h.ctx.handleStreamFrame({kind:'meeting_ready',reason:'persisted',session_id:'B',meeting_id:'saved-B'});
 reply({meeting:{id:'chosen-old'}});await pending;assert.equal(h.nodes.get('detail').textContent,'chosen-old');
});

test('UI and Rust exports share elapsed and Eastern labels across date and DST transitions',()=>{
 const h=harness();
 for (const fixture of require('../fixtures/transcript-timing.json')) {
  const segments=fixture.offsets.map((ms,i)=>d(i,ms,'word'+i));
  assert.equal(h.ctx.speechOrigin(segments),fixture.origin);
  const payload=h.ctx.storedTranscriptPayload({meeting:{title:'Shared fixture',started_at_ms:fixture.capture_start_ms},segments});
  fixture.labels.forEach(label=>{assert.ok(payload.text.includes('['+label+']'));assert.ok(payload.html.includes('['+label+']'));});
 }
});


test('meeting selection is accessible, survives list/search refresh, and clears for live view',async()=>{
 const h=harness();
 h.ctx.api=async()=>({meeting:{id:'A'}});
 h.ctx.renderDetail=()=>{};
 const rows=[{id:'A',title:'First',started_at_ms:1000},{id:'B',title:'Second',started_at_ms:2000}];
 h.ctx.renderList(rows);
 await h.ctx.openMeeting('A');
 assert.equal(h.nodes.get('list').children[0]['aria-current'],'true');
 assert.equal(h.nodes.get('list').children[1]['aria-current'],'false');
 h.ctx.renderList(rows);
 assert.equal(h.nodes.get('list').children[0]['aria-current'],'true');
 h.ctx.renderHits([{meeting_id:'A',meeting_title:'First',source:'notes',snippet:'match'}]);
 assert.equal(h.nodes.get('list').children[0]['aria-current'],'true');
 h.ctx.showLive();
 assert.equal(h.nodes.get('list').children[0]['aria-current'],'false');
});

test('live notes mount once per session, keep their original clock, and link to the saved identity',()=>{
 const mounts=[],links=[];
 const notes={RecordingClock:require('../../ui/notes.js').RecordingClock,flushAll:()=>Promise.resolve(),
  mount:(id,parent,api,options)=>mounts.push({id,options}),finishSession:(...args)=>links.push(args)};
 const h=harness(notes);h.ctx.refreshLibrary=()=>{};
 h.ctx.renderRecording({state:'recording',session_id:'A',started_at_ms:1000,elapsed_ms:125});h.ctx.showLive();
 assert.equal(mounts.length,1);assert.equal(mounts[0].id,'A');assert.equal(mounts[0].options.session,true);
 assert.ok(mounts[0].options.clock()>=125);
 h.ctx.renderRecording({state:'recording',session_id:'A',started_at_ms:1000,elapsed_ms:200});
 assert.equal(mounts.length,1,'status polling must not replace the focused editor');
 h.ctx.renderRecording({state:'recording',session_id:'B',started_at_ms:9000,elapsed_ms:0});
 assert.equal(mounts.length,2);assert.equal(mounts[0].options.clock(),null,'old draft cannot use the new capture clock');
 h.ctx.handleStreamFrame({kind:'meeting_ready',reason:'persisted',session_id:'B',meeting_id:'saved-B'});
 assert.deepEqual(links.at(-1),['B','saved-B']);
});

test('recovery navigation opens the selected draft and a late saved alias cannot steal a newer view',async()=>{
 let selected,alias;const recovered=[],opened=[];
 const notes={RecordingClock:require('../../ui/notes.js').RecordingClock,flushAll:()=>Promise.resolve(),mount(){},finishSession(){},
  mountRecovery:(parent,api,onOpen)=>{selected=onOpen;},mountRecovered:(id,parent,api,options)=>{recovered.push(id);alias=options.onSaved;}};
 const h=harness(notes);h.ctx.openMeeting=id=>opened.push(id);
 await h.ctx.showNoteDrafts();assert.equal(typeof selected,'function');selected('orphan-A');
 assert.deepEqual(recovered,['orphan-A']);h.ctx.showLive();alias('late-saved');assert.deepEqual(opened,[]);
 h.ctx.renderRecording({state:'recording',session_id:'live-A',started_at_ms:1000,elapsed_ms:100});
 h.ctx.showRecoveredNote('live-A');assert.ok(h.document.getElementById('live-pane'));
 assert.equal(recovered.length,1,'active draft returns to the live editor');
});

test('capture health distinguishes a healthy system leg from an exhausted microphone',()=>{
 const h=harness();
 h.ctx.renderRecording({state:'recording',session_id:'fixture-session',started_at_ms:1000,
 capture_health:{system:{state:'healthy',attempts:0,max_attempts:3},mic:{state:'exhausted',attempts:3,max_attempts:3}}});
 const panel=h.nodes.get('capture-health');
 assert.match(panel.textContent,/System audio: Healthy/);
 assert.match(panel.textContent,/Microphone: Automatic recovery stopped/);
 const retry=h.all(panel).find(n=>n.tagName==='button'&&!n.hidden);
 assert.ok(retry,'exhausted source needs a manual retry');
 assert.equal(retry.textContent,'Retry microphone');
 h.ctx.renderRecording({state:'finishing',session_id:'fixture-session',elapsed_ms:1000});
 assert.equal(panel.hidden,true);
 assert.equal(panel.textContent,'');
});

test('recovery polling preserves controls and retry sends the exact session and source once',async()=>{
 const h=harness(); const body={state:'recording',session_id:'fixture / A',started_at_ms:1000,
 capture_health:{system:{state:'healthy',attempts:0,max_attempts:3},mic:{state:'exhausted',attempts:3,max_attempts:3}}};
 h.ctx.renderRecording(body);const panel=h.nodes.get('capture-health');
 const button=h.all(panel).find(n=>n.tagName==='button'&&!n.hidden);
 let reply,calls=[];h.ctx.api=(url,opts)=>{calls.push([url,opts.method]);return new Promise(resolve=>reply=resolve);};
 const pending=button.listeners.click();assert.equal(button.disabled,true);
 h.ctx.renderRecording(body);
 assert.equal(h.all(panel).find(n=>n.tagName==='button'&&!n.hidden),button,'polling must preserve focusable elements');
 assert.equal(button.disabled,true);await button.listeners.click();assert.equal(calls.length,1);
 assert.deepEqual(calls,[['/api/recording/retry?session_id=fixture%20%2F%20A&source=mic','POST']]);
 reply({...body,capture_health:{...body.capture_health,mic:{state:'recovering',attempts:0,max_attempts:3,retry_in_ms:12000}}});await pending;
 assert.match(panel.textContent,/Recovering audio/);assert.match(panel.textContent,/next attempt in 12s/);
 assert.equal(button.hidden,true);
});

test('late recovery replies cannot restore a stopped or replaced recording',async()=>{
 const h=harness(); const body={state:'recording',session_id:'old',started_at_ms:1000,
 capture_health:{system:{state:'healthy'},mic:{state:'exhausted',attempts:3,max_attempts:3}}};
 h.ctx.renderRecording(body);const button=h.all(h.nodes.get('capture-health')).find(n=>n.tagName==='button'&&!n.hidden);
 let reply;h.ctx.api=url=>url.startsWith('/api/recording/retry') ? new Promise(resolve=>reply=resolve) : Promise.resolve({session_id:'new',deltas:[]});
 const pending=button.listeners.click();
 h.ctx.renderRecording({state:'finishing',session_id:'old',elapsed_ms:1000});
 h.ctx.renderRecording({...body,session_id:'new',capture_health:{system:{state:'healthy'},mic:{state:'confirming'}}});
 reply(body);await pending;
 assert.equal(h.run('liveSessionId'),'new');
 assert.match(h.nodes.get('capture-health').textContent,/Microphone: Checking audio delivery/);
 assert.equal(h.all(h.nodes.get('capture-health')).some(n=>n.tagName==='button'&&!n.hidden),false);
});

test('Stop disables capture retry immediately even before its response arrives',async()=>{
 const h=harness();const body={state:'recording',session_id:'fixture',started_at_ms:1000,
 capture_health:{system:{state:'healthy'},mic:{state:'exhausted'}}};
 h.ctx.renderRecording(body);const panel=h.nodes.get('capture-health');
 const retry=h.all(panel).find(n=>n.tagName==='button'&&!n.hidden);
 let resolveStop,calls=[];h.ctx.api=(url)=>{calls.push(url);return new Promise(resolve=>resolveStop=resolve);};
 const stopped=h.ctx.onRecord();
 assert.equal(panel.hidden,true,'a pending Stop must remove the retry action');
 h.ctx.renderRecording(body);assert.equal(panel.hidden,true,'a stale status poll cannot re-enable retry during Stop');
 assert.equal(h.nodes.get('record').disabled,true);await h.ctx.onRecord();
 await retry.listeners.click();assert.deepEqual(calls,['/api/recording/stop']);
 resolveStop({state:'finishing',session_id:'fixture',elapsed_ms:1000});await stopped;
 assert.equal(panel.hidden,true);
});

test('a status poll cannot swallow the current session retry error',async()=>{
 const h=harness(),messages=[];h.ctx.say=message=>messages.push(message);
 const body={state:'recording',session_id:'retry-error',started_at_ms:1000,
 capture_health:{system:{state:'healthy'},mic:{state:'exhausted',attempts:3,max_attempts:3}}};
 h.ctx.renderRecording(body);
 const button=h.all(h.nodes.get('capture-health')).find(n=>n.tagName==='button'&&!n.hidden);
 let reply;h.ctx.api=url=>url.startsWith('/api/recording/retry') ? new Promise(resolve=>reply=resolve) : Promise.resolve(body);
 const pending=button.listeners.click();
 await h.ctx.pollRecording();
 messages.length=0; // Ignore the harness's unrelated unauthorised bootstrap status.
 reply({...body,error:'Microphone retry was refused'});await pending;
 assert.deepEqual(messages,['Microphone retry was refused']);
 assert.equal(button.disabled,false,'a refused retry must remain available');
});

test('an accepted queued retry stays disabled through exhausted snapshots until the pump advances',async()=>{
 const h=harness();const body={state:'recording',session_id:'retry-queued',started_at_ms:1000,
 capture_health:{system:{state:'healthy'},mic:{state:'exhausted',attempts:3,max_attempts:3}}};
 h.ctx.renderRecording(body);const panel=h.nodes.get('capture-health');
 const button=h.all(panel).find(n=>n.tagName==='button'&&!n.hidden);
 h.ctx.api=async()=>body;
 await button.listeners.click();
 assert.equal(button.disabled,true,'POST acknowledgment is not pump acknowledgment');
 h.ctx.renderRecording(body);assert.equal(button.disabled,true,'old exhausted status must not re-enable Retry');
 h.ctx.renderRecording({...body,capture_health:{system:{state:'healthy'},mic:{state:'recovering',attempts:0,max_attempts:3}}});
 assert.equal(button.hidden,true);
 h.ctx.renderRecording(body);
 assert.equal(button.disabled,false,'a later exhausted episode may be retried again');
});

test('a pump transition observed before the POST reply releases the retry for a later episode',async()=>{
 const h=harness();const body={state:'recording',session_id:'retry-poll-first',started_at_ms:1000,
 capture_health:{system:{state:'healthy'},mic:{state:'exhausted',attempts:3,max_attempts:3}}};
 const recovering={...body,capture_health:{system:{state:'healthy'},mic:{state:'recovering',attempts:0,max_attempts:3}}};
 h.ctx.renderRecording(body);const panel=h.nodes.get('capture-health');
 const button=h.all(panel).find(n=>n.tagName==='button'&&!n.hidden);
 let reply;h.ctx.api=url=>url.startsWith('/api/recording/retry') ? new Promise(resolve=>reply=resolve) : Promise.resolve(recovering);
 const pending=button.listeners.click();await h.ctx.pollRecording();
 reply(body);await pending;
 assert.match(panel.textContent,/Recovering audio/,'the old POST snapshot cannot rewind a newer poll');
 h.ctx.renderRecording(body);
 assert.equal(button.disabled,false,'the pump already acknowledged the previous retry');
});


test('incomplete native cleanup explains restart and offers no retry',()=>{
 const h=harness();
 h.ctx.renderRecording({state:'recording',session_id:'fixture-session',elapsed_ms:1000,
 capture_health:{system:{state:'healthy'},mic:{state:'cleanup_blocked'}}});
 const panel=h.nodes.get('capture-health');
 assert.match(panel.textContent,/System audio: Healthy/);
 assert.match(panel.textContent,/Microphone: Audio cleanup incomplete; reopen Murmur/);
 assert.equal(h.all(panel).some(n=>n.tagName==='button'&&!n.hidden),false);
});

test('preparation has no recording clock or red badge and Cancel does not require another consent tick',async()=>{
 const h=harness();
 h.ctx.renderRecording({state:'preparing',started_at_ms:1000,elapsed_ms:500});
 assert.equal(h.nodes.get('recording').hidden,false);
 assert.equal(h.nodes.get('recording').textContent,'preparing…');
 assert.equal(h.nodes.get('recording').className,'preparing');
 assert.equal(h.nodes.get('elapsed').hidden,true);
 assert.equal(h.nodes.get('record').textContent,'Cancel');
 assert.equal(h.nodes.get('record').disabled,false);
 const called=[];
 h.ctx.api=async path=>{called.push(path);return {state:'preparing',preparation_cancel_requested:true};};
 await h.ctx.onRecord();
 assert.equal(called[0],'/api/recording/stop');
 assert.ok(!called.some(path=>path.includes('/start')));
 assert.equal(h.nodes.get('record').disabled,true);
});

test('a late Start reply cannot replace the cancellation of owned preparation',async()=>{
 const h=harness();h.nodes.get('consent').checked=true;
 let reply, starts=0;
 h.ctx.api=path=>path.includes('/start') && starts++===0?new Promise(resolve=>{reply=resolve;}):Promise.resolve({state:'preparing',preparation_cancel_requested:true});
 const start=h.ctx.onRecord();
 h.ctx.renderRecording({state:'preparing'});
 await h.ctx.onRecord();
 reply({state:'recording',session_id:'late-source',started_at_ms:1000});
 await start;
 assert.equal(h.nodes.get('recording').className,'preparing');
 assert.equal(h.nodes.get('record').disabled,true);
 assert.equal(h.nodes.get('elapsed').hidden,true);
});

test('capture setup offers Stop and never claims that audio has not started',async()=>{
 const h=harness();const paths=[];
 h.ctx.renderRecording({state:'starting',preparation_cancel_requested:false});
 assert.equal(h.nodes.get('record').textContent,'Stop');
 assert.equal(h.nodes.get('recording').textContent,'starting capture…');
 h.ctx.api=async p=>{paths.push(p);return {state:'starting',preparation_cancel_requested:true};};
 await h.ctx.onRecord();
 assert.equal(paths[0],'/api/recording/stop');
 assert.match(h.nodes.get('status').textContent,/Stopping capture/);
 assert.doesNotMatch(h.nodes.get('status').textContent,/Cancelled|Audio has not started/);
});

test('pending Start polls setup every second so Cancel is promptly available',async()=>{
 const h=harness(),intervals=[];let release;
 h.ctx.setInterval=(_,ms)=>{intervals.push(ms);return 1;};
 h.nodes.get('consent').checked=true;
 h.ctx.api=()=>new Promise(resolve=>{release=resolve;});
 const pending=h.ctx.onRecord();
 assert.ok(intervals.includes(1000));
 h.ctx.renderRecording({state:'preparing'});
 assert.equal(h.nodes.get('record').textContent,'Cancel');
 assert.equal(h.nodes.get('record').disabled,false);
 release({state:'preparing'});await pending;
});

test('setup diagnostics never claim a recording or transcription failure before capture readiness',()=>{
 const h=harness();
 h.ctx.renderRecording({state:'starting',transcription_error:'Stop requested; any buffered audio will be saved'});
 assert.match(h.nodes.get('status').textContent,/^Capture setup:/);
 h.ctx.renderRecording({state:'preparing',transcription_error:'Model unavailable'});
 assert.match(h.nodes.get('status').textContent,/^Preparation:/);
 assert.doesNotMatch(h.nodes.get('status').textContent,/Recording, but/);
});

const speechStatus=(overrides={})=>({source:'system',provider:'deepgram',model:'nova-3',revision:null,state:'cloud',epoch:0,from_ms:0,switch_reason:null,pending_audio_ms:3200,word_timestamps_supported:true,diarization_supported:true,worker_running:true,error:null,...overrides});
test('live source status follows the actual fallback engine, original clock and pending coverage',()=>{
 const h=harness();
 h.ctx.renderRecording({state:'recording',session_id:'engine-A',started_at_ms:1000,speech_status:[speechStatus()]});
 const panel=h.nodes.get('speech-health');assert.equal(panel.hidden,false);
 assert.match(panel.textContent,/System audio.*deepgram.*nova-3/i);assert.match(panel.textContent,/3.2s.*pending/i);
 h.ctx.renderRecording({state:'recording',session_id:'engine-A',started_at_ms:1000,speech_status:[speechStatus({provider:'whispercpp',model:'small.en',state:'local',epoch:1,from_ms:17000,switch_reason:'transport_budget',word_timestamps_supported:false,diarization_supported:false})]});
 assert.match(panel.textContent,/small.en/);assert.doesNotMatch(panel.textContent,/nova-3/);
 assert.match(panel.textContent,/network retry budget/i);assert.match(panel.textContent,/audio.*17/);
 assert.match(panel.textContent,/no remote speaker labels/i);
});
test('incomplete native work remains visible after Stop and disappears on Idle',()=>{
 const h=harness();h.ctx.refreshLibrary=()=>{};
 h.ctx.renderRecording({state:'finishing',session_id:'engine-A',started_at_ms:1000,ended_at_ms:41000,elapsed_ms:40000,speech_status:[speechStatus({provider:'whispercpp',model:'small.en',state:'incomplete',worker_running:true,error:'inference timed out'})]});
 const panel=h.nodes.get('speech-health');assert.equal(panel.hidden,false);assert.match(panel.textContent,/incomplete/i);assert.match(panel.textContent,/Start waits for cleanup/i);
 h.ctx.renderRecording({state:'idle',speech_status:[speechStatus()]});assert.equal(panel.hidden,true);assert.equal(panel.textContent,'');
});
test('legacy unknown coverage never renders as zero pending or confirmed complete, and model text is inert',()=>{
 const h=harness();h.ctx.renderRecording({state:'recording',session_id:'legacy',started_at_ms:1000,speech_status:[speechStatus({model:'<img src=x>',state:'closed',pending_audio_ms:null,epoch:null,from_ms:null,worker_running:null})]});
 const panel=h.nodes.get('speech-health');assert.match(panel.textContent,/coverage.*not measured/i);assert.doesNotMatch(panel.textContent,/0s.*pending|transcription complete/i);
 assert.match(panel.textContent,/<img src=x>/);assert.ok(h.all(panel).every(node=>node.tagName!=='img'));
});

test('source details stay expanded and focused controls are preserved across status polls',()=>{
 const h=harness();
 const body={state:'recording',session_id:'engine-A',started_at_ms:1000,speech_status:[speechStatus()]};
 h.ctx.renderRecording(body);
 const details=h.all(h.nodes.get('speech-health')).find(node=>node.tagName==='details');
 details.open=true;
 h.ctx.renderRecording({...body,speech_status:[speechStatus({pending_audio_ms:700})]});
 const updated=h.all(h.nodes.get('speech-health')).find(node=>node.tagName==='details');
 assert.equal(updated,details);assert.equal(updated.open,true);
});

test('the actual whisper.cpp provider ID renders the friendly engine name',()=>{
 const h=harness();h.ctx.renderRecording({state:'recording',session_id:'real-provider',started_at_ms:1000,speech_status:[speechStatus({provider:'whispercpp',model:'small.en',state:'local'})]});
 const panel=h.nodes.get('speech-health');assert.match(panel.textContent,/Whisper \/ small.en/);assert.doesNotMatch(panel.textContent,/whispercpp/);
});
test('the speech helper provider ID renders the runtime name beside Parakeet',()=>{
 const h=harness();h.ctx.renderRecording({state:'recording',session_id:'parakeet',started_at_ms:1000,speech_status:[speechStatus({provider:'fotw-speechd',model:'parakeet-unified',state:'local'})]});
 const panel=h.nodes.get('speech-health');assert.match(panel.textContent,/FluidAudio \/ parakeet-unified/);assert.doesNotMatch(panel.textContent,/fotw-speechd/);
});
test('legacy failures retain their warning while a durable epoch zero uses a recovery notice',()=>{
 const h=harness();const base={state:'recording',session_id:'errors',started_at_ms:1000,transcription_error:'The API key was rejected'};
 h.ctx.renderRecording({...base,speech_status:[speechStatus({epoch:null,from_ms:null,pending_audio_ms:null,state:'closed',worker_running:null})]});
 assert.match(h.nodes.get('status').textContent,/Recording, but transcription is failing:/);
 h.ctx.renderRecording({...base,speech_status:[speechStatus({epoch:0})]});
 assert.match(h.nodes.get('status').textContent,/^Recording notice:/);
});


test('saved meetings retain actual source engine boundaries on the recording clock',()=>{
 const h=harness();h.ctx.actionsRow=()=>null;h.ctx.mountGithubSync=()=>{};h.ctx.mountSharingDocument=()=>{};
 h.ctx.renderDetail({meeting:{id:'saved',title:'Synthetic',started_at_ms:1000},segments:[],speech_provenance:[
 {source:'system',epoch:0,from_sample:0,through_sample:272000,provider:'deepgram',model:'nova-3',revision:null,reason:null,capabilities:{diarization:'both',wordTimestamps:'both'}},
 {source:'system',epoch:1,from_sample:272000,through_sample:480000,provider:'whispercpp',model:'small.en',revision:'fixture-sha',reason:'transport_budget',capabilities:{diarization:'none',wordTimestamps:'none'}}]});
 const content=h.nodes.get('detail').textContent;
 assert.match(content,/Transcription sources/);assert.match(content,/Deepgram \/ nova-3/);assert.match(content,/Whisper \/ small.en/);
 assert.match(content,/0:17/);assert.match(content,/0:30/);assert.match(content,/network retry budget/i);assert.match(content,/Speaker labels unavailable/);
 assert.match(content,/original recording clock/i);assert.doesNotMatch(content,/All audio transcribed/);
});
test('old meeting details explicitly preserve unknown engine history',()=>{
 const h=harness();h.ctx.actionsRow=()=>null;h.ctx.mountGithubSync=()=>{};h.ctx.mountSharingDocument=()=>{};
 h.ctx.renderDetail({meeting:{id:'old',title:'Synthetic',started_at_ms:1000},segments:[]});
 assert.match(h.nodes.get('detail').textContent,/Engine history was not recorded/);
});


test('unconfirmed saved epochs never claim processed audio and metadata remains text',()=>{
 const h=harness();const panel=h.ctx.renderSavedSpeechProvenance([{source:'system',epoch:0,from_sample:16000,through_sample:null,provider:'constructor',model:'<img src=x onerror=alert(1)>',revision:null,reason:null,capabilities:{}}]);
 assert.match(panel.textContent,/no confirmed processed audio/);assert.doesNotMatch(panel.textContent,/Audio processed/);
 assert.match(panel.textContent,/constructor \/ <img/);assert.equal(h.all(panel).some(n=>n.tagName==='img'),false);
});

test('closed local-only streams explain that native cleanup still blocks Start',()=>{
 const h=harness();h.ctx.refreshLibrary=()=>{};
 h.ctx.renderRecording({state:'finishing',session_id:'legacy-local',started_at_ms:1000,ended_at_ms:2000,speech_status:[speechStatus({provider:'whispercpp',model:'small.en',state:'closed',epoch:null,from_ms:null,pending_audio_ms:null,worker_running:true})]});
 const panel=h.nodes.get('speech-health');assert.match(panel.textContent,/Start waits for cleanup/);assert.match(panel.textContent,/Coverage not measured/);
 h.ctx.renderRecording({state:'idle'});assert.equal(panel.hidden,true);
});


test('partial updates retain committed rows and do bounded rendering work with long history',()=>{
 const h=harness();start(h);h.nodes.get('detail').scrollTop=900;
 h.ctx.appendDeltas(Array.from({length:10000},(_,i)=>d(i,17000+i*1000,'line'+i)));
 h.ctx.appendDeltas([{...d(-1,10018000,'first partial'),is_final:false}]);
 const body=h.document.getElementById('segments'),first=body.children[0];
 let rows=0,sortedSamples=0;const render=h.ctx.segmentRow,order=h.ctx.orderedSegments;
 h.ctx.segmentRow=(...args)=>{rows++;return render(...args);};
 h.ctx.orderedSegments=segments=>{sortedSamples+=segments.length;return order(segments);};
 h.nodes.get('detail').scrollTop=20;
 for(let i=0;i<40;i++)h.ctx.appendDeltas([{...d(-1,10018000,'partial '+i),is_final:false}]);
 assert.equal(body.children[0],first,'stable committed speech must retain its node');
 assert.equal(body.children.length,200);
 assert.equal(rows,40,'only the changing partial should be rendered');
 assert.equal(sortedSamples,0,'partial updates must not rescan/sort committed history');
 assert.equal(h.nodes.get('detail').scrollTop,20,'reading position must be retained');
 assert.match(body.textContent,/partial 39/);
 assert.match(h.ctx.livePayload().text,/line0\n/,'copy still includes offscreen history');
 assert.doesNotMatch(h.ctx.livePayload().text,/partial 39/);
});


test('new finals and first partial cannot evict speech while reading live history',()=>{
 const h=harness();start(h);h.nodes.get('detail').scrollTop=900;
 h.ctx.appendDeltas(Array.from({length:220},(_,i)=>d(i,i*1000,'line'+i)));
 const body=h.document.getElementById('segments'),anchor=body.children[0];
 h.nodes.get('detail').scrollTop=20;
 h.ctx.appendDeltas([{...d(-1,220000,'new partial'),is_final:false}]);
 assert.equal(body.children[0],anchor,'adding a partial cannot trim the row under the reader');
 for(let i=220;i<240;i++)h.ctx.appendDeltas([d(i,i*1000,'line'+i)]);
 assert.equal(body.children[0],anchor,'incoming finals cannot advance the visible history window');
 assert.equal(h.nodes.get('detail').scrollTop,20);
 assert.ok(body.children.length<=200);
 assert.match(h.ctx.livePayload().text,/line239/,'copy includes new finals outside the frozen viewport');
 const latest=h.document.getElementById('live-latest');assert.ok(latest);assert.equal(latest.hidden,false);
 latest.listeners.click();
 assert.match(body.textContent,/line239/);assert.notEqual(body.children[0],anchor,'resuming follow advances the bounded window');
 assert.equal(h.nodes.get('detail').scrollTop,h.nodes.get('detail').scrollHeight);
 assert.ok(body.children.length<=200);assert.equal(latest.hidden,true);
});


test('scrolling back to the bottom resumes finals, and navigation cannot reuse a paused window',()=>{
 const h=harness();start(h);h.nodes.get('detail').scrollTop=900;
 h.ctx.appendDeltas(Array.from({length:205},(_,i)=>d(i,i*1000,'row'+i)));
 h.nodes.get('detail').scrollTop=20;h.ctx.appendDeltas([d(205,205000,'newest final')]);
 const paused=h.document.getElementById('segments');assert.doesNotMatch(paused.textContent,/newest final/);
 h.nodes.get('detail').scrollTop=900;h.nodes.get('detail').onscroll();
 assert.match(paused.textContent,/newest final/);
 h.nodes.get('detail').scrollTop=20;h.ctx.appendDeltas([d(206,206000,'after pause')]);
 h.old();h.ctx.appendDeltas([d(207,207000,'while away')]);h.ctx.showLive();
 assert.match(h.document.getElementById('segments').textContent,/while away/);
 assert.notEqual(h.document.getElementById('segments'),paused);
});

// #245: live captions are pending rows keyed by utterance, never copied or saved.
const caption=(utterance,start_ms,text,channel='system')=>({...d(-1,start_ms,text,channel),is_final:false,utterance:`caption-${channel}-1-${utterance}`});
test('live captions keep one greyed row per utterance, revise it in place, and give way to final text',()=>{
 // A reader following the bottom; a scrolled-up reader's view stays frozen.
 const h=harness();start(h);h.nodes.get('detail').scrollTop=900;const rows=()=>h.document.getElementById('segments').textContent;
 h.ctx.appendDeltas([caption(1,17000,'hello'),caption(1,17000,'hello there')]);
 assert.match(rows(),/hello there/);assert.equal((rows().match(/hello/g)||[]).length,1,'a revision replaces its row');
 h.ctx.appendDeltas([caption(2,19000,'how are')]);
 assert.match(rows(),/hello there/);assert.match(rows(),/how are/);
 // The final engine's text for the first utterance covers its caption only.
 h.ctx.appendDeltas([d(0,17000,'Hello there.')]);
 assert.match(rows(),/Hello there\./);assert.doesNotMatch(rows(),/hello there/);assert.match(rows(),/how are/);
 assert.doesNotMatch(h.ctx.livePayload().text,/how are/,'captions are never copied');
 // A caption on the other channel is untouched by this channel's final.
 h.ctx.appendDeltas([caption(1,17500,'mine','mic'),d(1,19000,'How are you?')]);
 assert.match(rows(),/mine/);assert.doesNotMatch(rows(),/how are(?! you)/);
});
test('an echo-suppressed final clears the captions it covers on that channel',()=>{
 const h=harness();start(h);
 h.ctx.appendDeltas([caption(1,17000,'echo','mic'),{...d(-1,17000,'','mic'),is_final:false}]);
 assert.doesNotMatch(h.document.getElementById('segments').textContent,/echo/);
});
test('paused live captions are reported on the source without implying lost transcription',()=>{
 const h=harness();
 h.ctx.renderRecording({state:'recording',session_id:'cap',started_at_ms:1000,speech_status:[speechStatus({provider:'whispercpp',model:'small.en',state:'local',captions:'paused'})]});
 const panel=h.nodes.get('speech-health');assert.equal(panel.hidden,false);
 assert.match(panel.textContent,/Live captions paused/);assert.match(panel.textContent,/Local transcription/);
 assert.doesNotMatch(panel.textContent,/incomplete|failing/i);
 h.ctx.renderRecording({state:'recording',session_id:'cap',started_at_ms:1000,speech_status:[speechStatus({provider:'whispercpp',model:'small.en',state:'local',captions:'live'})]});
 assert.doesNotMatch(panel.textContent,/paused/);
});
test('a live caption arriving after the final text that covers it stays gone',()=>{
 // #245 review: the caption engine commits after the final engine has landed.
 const h=harness();start(h);h.nodes.get('detail').scrollTop=900;const rows=()=>h.document.getElementById('segments').textContent;
 h.ctx.appendDeltas([caption(1,17000,'hello'),d(0,17000,'Hello there.'),caption(1,17000,'hello there')]);
 assert.match(rows(),/Hello there\./);assert.doesNotMatch(rows(),/hello there/);
 // A suppressed echo's clearing partial covers the mic channel the same way.
 h.ctx.appendDeltas([{...d(-1,20000,'','mic'),is_final:false},caption(1,20000,'echo','mic')]);
 assert.doesNotMatch(rows(),/echo/);
 // The next utterance still shows.
 h.ctx.appendDeltas([caption(2,18500,'how are')]);assert.match(rows(),/how are/);
});

test('a recording started elsewhere (menu bar, pop-up) opens the live view in an idle tab', () => {
  const h = harness();
  h.ctx.renderRecording({ state: 'idle' });
  assert.equal(h.ctx.liveIsShowing(), false);
  h.ctx.renderRecording({ state: 'recording', session_id: 'B', started_at_ms: 1000 });
  assert.equal(h.ctx.liveIsShowing(), true);
  h.ctx.appendDeltas([d(0, 17000, 'hello from the popup')]);
  assert.match(h.document.getElementById('segments').textContent, /hello from the popup/);
});

test('a start that goes through preparing still opens the live view once it is recording', () => {
  const h = harness();
  h.ctx.renderRecording({ state: 'idle' });
  h.ctx.renderRecording({ state: 'preparing', session_id: 'B' });
  h.ctx.renderRecording({ state: 'recording', session_id: 'B', started_at_ms: 1000 });
  assert.equal(h.ctx.liveIsShowing(), true);
});

test('later polls do not pull the user back after they open a saved meeting', () => {
  const h = harness();
  h.ctx.renderRecording({ state: 'idle' });
  h.ctx.renderRecording({ state: 'recording', session_id: 'B', started_at_ms: 1000 });
  h.old();
  assert.equal(h.ctx.liveIsShowing(), false);
  h.ctx.renderRecording({ state: 'recording', session_id: 'B', started_at_ms: 1000 });
  assert.equal(h.ctx.liveIsShowing(), false);
});

test('a new session while still recording opens the live view for it', () => {
  const h = harness();
  h.ctx.renderRecording({ state: 'idle' });
  h.ctx.renderRecording({ state: 'recording', session_id: 'B', started_at_ms: 1000 });
  h.old();
  assert.equal(h.ctx.liveIsShowing(), false);
  h.ctx.renderRecording({ state: 'recording', session_id: 'C', started_at_ms: 9000 });
  assert.equal(h.ctx.liveIsShowing(), true, 'back-to-back meetings switch to the new one');
});

test('showing live while already live still cancels a pending saved-meeting load', async () => {
  const h = harness(); let finish;
  h.ctx.api = () => new Promise(resolve => { finish = resolve; });
  h.ctx.renderDetail = detail => { h.nodes.get('detail').textContent = detail.meeting.id; };
  h.ctx.renderRecording({ state: 'idle' });
  h.ctx.renderRecording({ state: 'recording', session_id: 'B', started_at_ms: 1000 });
  const loading = h.ctx.openMeeting('saved-1');
  h.ctx.showLive();
  finish({ meeting: { id: 'saved-1' }, segments: [] });
  await loading;
  assert.equal(h.ctx.liveIsShowing(), true);
});

test('saved capture diagnostics name the affected leg and render as text',()=>{
 const h=harness();h.ctx.actionsRow=()=>null;h.ctx.mountGithubSync=()=>{};h.ctx.mountSharingDocument=()=>{};
 const detail={meeting:{id:'old',title:'Synthetic',started_at_ms:1000},segments:[]};
 h.ctx.renderDetail(detail);
 assert.doesNotMatch(h.nodes.get('detail').textContent,/Capture diagnostics/);
 h.ctx.renderDetail({...detail,capture_status:'degraded',capture_detail:'capture (mic): the device stalled\ncapture (system): 42 samples dropped <img src=x>'});
 const pane=h.nodes.get('detail');
 assert.match(pane.textContent,/Capture diagnostics/);
 assert.match(pane.textContent,/capture \(mic\): the device stalled/);
 assert.match(pane.textContent,/capture \(system\): 42 samples dropped <img src=x>/);
 assert.equal(h.all(pane).some(n=>n.tagName==='img'),false);
});

test('leaving warns while capture is active, including while awaiting Stop confirmation', async () => {
  const h = harness();
  assert.equal(h.windowEvents.has('beforeunload'), false);
  start(h);
  let confirmStop;
  const requests = [];
  h.ctx.api = path => {
    requests.push(path);
    return new Promise(resolve => { confirmStop = resolve; });
  };
  const pending = h.ctx.onRecord();
  const event = new Event('beforeunload', {cancelable:true});
  h.windowEvents.get('beforeunload')?.(event);
  assert.equal(event.defaultPrevented, true);
  assert.deepEqual(requests, ['/api/recording/stop']);
  confirmStop({state:'finishing', session_id:'B'});
  await pending;
  assert.equal(h.windowEvents.has('beforeunload'), false);
});

test('a failed Stop leaves an explicit warning and keeps Stop available', async () => {
  const h = harness();
  start(h);
  h.ctx.api = async () => { throw new Error('connection lost'); };
  await h.ctx.onRecord();
  assert.match(h.nodes.get('status').textContent, /Could not confirm.*still be recording/);
  assert.equal(h.nodes.get('record').disabled, false);
  assert.equal(h.windowEvents.has('beforeunload'), true);
  h.ctx.refreshLibrary = () => {};
  h.ctx.renderRecording({state:'idle'});
  assert.equal(h.windowEvents.has('beforeunload'), false);
});

test('a Stop response that still reports recording keeps the leave warning armed', async () => {
  const h = harness();
  start(h);
  h.ctx.api = async () => ({state:'recording', session_id:'B', started_at_ms:1000});
  await h.ctx.onRecord();
  assert.match(h.nodes.get('status').textContent, /Could not confirm.*still be recording/);
  assert.equal(h.nodes.get('record').disabled, false);
  assert.equal(h.windowEvents.has('beforeunload'), true);
});

test('leaving warns during pending Start and clears when Start is refused', async () => {
  const h = harness();
  h.nodes.get('consent').checked = true;
  let reply;
  h.ctx.api = () => new Promise(resolve => { reply = resolve; });
  const pending = h.ctx.onRecord();
  assert.equal(h.windowEvents.has('beforeunload'), true);
  h.ctx.renderRecording({state:'starting'});
  assert.equal(h.windowEvents.has('beforeunload'), true);
  reply({state:'idle', error:'consent_required'});
  await pending;
  assert.equal(h.windowEvents.has('beforeunload'), false);
});

test('objection stops and discards the named capture in one request', async () => {
  const h = harness();
  h.ctx.refreshLibrary = () => {};
  start(h);
  h.ctx.appendDeltas([d(0, 1000, 'discarded text')]);
  const requests = [];
  h.ctx.api = async (url, options) => {
    requests.push([url, options.method]);
    return {state: 'idle'};
  };
  assert.equal(h.nodes.get('record-objection').hidden, false);
  await h.ctx.onObjection();
  assert.deepEqual(requests, [['/api/recording/object?session_id=B', 'POST']]);
  assert.equal(h.nodes.get('record-objection').hidden, true);
  assert.equal(h.document.getElementById('live-pane'), null);
  assert.doesNotMatch(h.ctx.livePayload().text, /discarded text/);
  assert.match(h.nodes.get('status').textContent, /stopped and deleted/);
});

test('a failed Start consumes its acknowledgement', async () => {
  const h = harness();
  const consent = h.nodes.get('consent');
  consent.checked = true;
  let calls = 0;
  h.ctx.api = async () => { calls++; return {state: 'idle', error: 'cannot start'}; };
  await h.ctx.onRecord();
  assert.equal(consent.checked, false);
  await h.ctx.onRecord();
  assert.equal(calls, 1);
});

test('an experimental canceller is labelled while recording and cleared when idle',()=>{
  const h=harness();const note=h.nodes.get('experimental-processing');
  h.ctx.renderRecording({state:'recording',session_id:'B',started_at_ms:1000});
  assert.equal(note.hidden,true,'the default recording shows no label');
  h.ctx.renderRecording({state:'recording',session_id:'B',started_at_ms:1000,experimental_processing:'EXPERIMENTAL echo cancellation (LocalVQE v1.4, unqualified)'});
  assert.equal(note.hidden,false);
  assert.match(note.textContent,/EXPERIMENTAL echo cancellation/);
  assert.match(note.textContent,/is on/);
  assert.doesNotMatch(note.textContent,/is cleaning/,'admission is not proof that intervals were processed');
  assert.match(note.textContent,/original/i);
  h.ctx.renderRecording({state:'finishing',session_id:'B',started_at_ms:1000,experimental_processing:'EXPERIMENTAL echo cancellation'});
  assert.equal(note.hidden,false,'still named while the meeting finishes');
  h.ctx.refreshLibrary=()=>{};h.ctx.renderRecording({state:'idle'});
  assert.equal(note.hidden,true);assert.equal(note.textContent,'');
});
test('a mid-meeting auth handoff marks both tracks independently and preserves first speech', () => {
  const h = harness();
  start(h);
  h.ctx.appendDeltas([d(0, 17000, 'cloud words'), d(1, 600000, 'local words'), d(2, 601000, 'mic words', 'mic')]);
  const update = {state: 'recording', session_id: 'B', speech_status: [
    {source: 'system', provider: 'whispercpp', model: 'small.en', state: 'local', epoch: 1,
      from_ms: 600000, from_provider: 'deepgram', switch_reason: 'auth'},
    {source: 'mic', provider: 'deepgram', model: 'nova', state: 'cloud', epoch: 0},
  ]};
  h.nodes.get('detail').scrollTop = 900;
  h.ctx.renderRecording(update);
  h.ctx.renderRecording(update);
  const rows = h.document.getElementById('segments').textContent;
  const marker = /System audio switched from Deepgram to Whisper \/ small\.en/;
  assert.match(rows, marker);
  assert.ok(rows.indexOf('cloud words') < rows.search(marker));
  assert.ok(rows.search(marker) < rows.indexOf('local words'));
  assert.doesNotMatch(rows, /Microphone switched/);
  const copy = h.ctx.livePayload();
  assert.match(copy.text, /00:00:00.*cloud words/);
  assert.match(copy.text, /00:09:43.*local words/);
  assert.equal(copy.text.match(/System audio switched/g)?.length, 1);
  assert.match(copy.html, marker);
  h.ctx.refreshLibrary = () => {};
  h.ctx.renderRecording({state: 'idle'});
  assert.match(h.ctx.livePayload().text, marker);
  start(h, 'C');
  assert.doesNotMatch(h.ctx.livePayload().text, marker);
});

test('saved transcript and copy include the switch in capture order without changing speaker times', () => {
  const h = harness();
  const detail = {
    meeting: {id: 'saved-B', title: 'Saved', started_at_ms: 1000},
    segments: [d(0, 17000, 'cloud words'), d(1, 600000, 'local words')],
    speech_provenance: [
      {source: 'system', epoch: 0, provider: 'deepgram', from_sample: 0},
      {source: 'system', epoch: 1, provider: 'whispercpp', model: 'small.en', from_sample: 9600000, reason: 'auth'},
    ],
  };
  h.ctx.actionsRow = () => null;
  h.ctx.mountGithubSync = () => {};
  h.ctx.mountSharingDocument = () => {};
  h.ctx.renderDetail(detail);
  assert.match(h.document.getElementById('segments').textContent, /cloud wordsRecording 10:00.*System audio switched.*local words/);
  const payload = h.ctx.storedTranscriptPayload(detail);
  assert.match(payload.text, /cloud words\n.*System audio switched from Deepgram to Whisper \/ small\.en.*\n.*00:09:43.*local words/);
  assert.match(payload.html, /credentials refused/);
});

test('an in-flight library refresh cannot replace results for a new search', async () => {
  const h = harness();
  const search = h.nodes.get('search');
  search.value = '';
  let respond;
  h.ctx.api = () => new Promise(resolve => { respond = resolve; });
  const loading = h.ctx.loadMeetings();
  search.value = 'agenda';
  h.ctx.renderHits([{ meeting_id: 'A', meeting_title: 'Planning', source: 'notes', snippet: 'agenda' }]);
  respond({ meetings: [] });
  await loading;
  assert.match(h.nodes.get('list').textContent, /Planning/);
});

test('an unavailable library reports the error in the library pane', async () => {
  const h = harness();
  h.nodes.get('search').value = '';
  h.ctx.api = async () => { throw Error('unavailable'); };
  await h.ctx.loadMeetings();
  assert.match(h.nodes.get('list').textContent, /Could not load the library/);
});

test('a failed saved meeting load leaves a way back to the active recording', async () => {
  const h = harness();
  start(h);
  h.ctx.api = async () => { throw Error('unavailable'); };
  await h.ctx.openMeeting('A');
  assert.match(h.nodes.get('detail').textContent, /Could not open that meeting/);
  assert.equal(h.nodes.get('return-live').hidden, false);
  assert.equal(h.nodes.get('return-live').textContent, 'Return to recording');
  h.ctx.renderRecording({ state: 'finishing', session_id: 'B' });
  assert.equal(h.nodes.get('return-live').textContent, 'Return to recording');
  h.ctx.showLive();
  assert.equal(h.ctx.liveIsShowing(), true);
});

test('a background library load leaves an active search alone', async () => {
  const h = harness();
  h.nodes.get('search').value = 'agenda';
  let requests = 0;
  h.ctx.api = async () => { requests++; return { meetings: [] }; };
  await h.ctx.loadMeetings();
  assert.equal(requests, 0);
});

test('a lost meeting stays visible across idle polls and reload until the next recording',()=>{
 const failure={state:'idle',last_failure:'The last meeting was not saved. Check the disk.'};
 const h=harness();h.ctx.refreshLibrary=()=>{};start(h);
 h.ctx.renderRecording({state:'finishing',session_id:'B',elapsed_ms:5000});
 h.ctx.renderRecording(failure);
 assert.doesNotMatch(h.nodes.get('status').textContent,/^Saved/);
 for(const page of [h,harness()]){
   page.ctx.renderRecording(failure);
   const alert=page.nodes.get('recording-failure');
   assert.equal(alert.hidden,false);
   assert.equal(alert.textContent,failure.last_failure);
   assert.equal(page.nodes.get('recording').hidden,true);
   start(page,'C');
   assert.equal(alert.hidden,true);
   assert.equal(alert.textContent,'');
 }
});

test('a poll that skips finishing clears the recording notice on failure',()=>{
 const h=harness();h.ctx.refreshLibrary=()=>{};start(h);
 h.ctx.say('Recording.');
 h.ctx.renderRecording({state:'idle',last_failure:'The last meeting was not saved.'});
 assert.equal(h.nodes.get('status').textContent,'');
 assert.equal(h.nodes.get('recording-failure').hidden,false);
});
