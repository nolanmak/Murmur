const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');
function harness(uiDir=path.join(__dirname,'../../ui')) {
  class Element {
    constructor(tag) { this.tagName=tag;this.children=[];this.listeners={};this.dataset={};this.classList={add(){},toggle(){}}; }
    get firstChild(){return this.children[0];}
    get isConnected(){return this===root||Boolean(this.parent?.isConnected);}
    get textContent(){return (this.ownText||'')+this.children.map(c=>c.textContent).join('');}
    set textContent(t){this.ownText=String(t);this.children=[];}
    appendChild(n){n.parent=this;this.children.push(n);return n;}
    append(...nodes){for(const n of nodes)this.appendChild(n);}
    removeChild(n){this.children.splice(this.children.indexOf(n),1);n.parent=null;}
    addEventListener(k,f){this.listeners[k]=f;}
    setAttribute(k,v){this[k]=v;}
    scrollIntoView(){this.scrolled=true;}
    focus(){document.activeElement=this;}
    click(){if(!this.disabled)this.listeners.click?.();}
  }
  const root=new Element('body'),detail=root.appendChild(new Element('section'));detail.id='detail';
  for(const id of ['status','list'])root.appendChild(new Element('div')).id=id;
  const all=(n=root)=>[n,...n.children.flatMap(all)];
  const document={createElement:t=>new Element(t),createTextNode:t=>{const n=new Element('#text');n.textContent=t;return n;},getElementById:id=>all().find(n=>n.id===id)||null};
  const ctx=vm.createContext({document,Date,Intl,Set,Map,URLSearchParams,window:{location:{search:''}},localStorage:{getItem:()=>null},setInterval:()=>1,clearInterval(){},setTimeout(){},clearTimeout(){},XMLSerializer:class{serializeToString(n){return n.textContent;}}});
  vm.runInContext(fs.readFileSync(path.join(uiDir,'app.js'),'utf8'),ctx);
  for(const name of ['mountGithubSync','mountSharingDocument','paintLiveNavigation'])ctx[name]=()=>{};
  ctx.actionsRow=()=>null;ctx.noSummaryReason=()=>null;
  let rowsCreated=0;const row=ctx.segmentRow;ctx.segmentRow=(...args)=>{rowsCreated++;return row(...args);};
  return {ctx,detail,all,document,get rowsCreated(){return rowsCreated;},button:label=>all().find(n=>n['aria-label']===label)};
}
const segments=n=>Array.from({length:n},(_,idx)=>({idx,start_ms:17000+idx*1000,end_ms:18000+idx*1000,channel:idx%2?'mic':'system',speaker:idx%2?'me':'S0',text:'line '+idx+' 日本語 😀'}));
test('returning to live view releases the old sharing document panel',()=>{
 const {spawnSync}=require('node:child_process');
 const source=`
   const fs=require('node:fs'),vm=require('node:vm'),path=require('node:path');
   const harness=(${harness.toString()});
   (async()=>{
     const uiDir=${JSON.stringify(path.join(__dirname,'../../ui'))},h=harness(uiDir);
     vm.runInContext(fs.readFileSync(path.join(uiDir,'documents.js'),'utf8'),h.ctx);
     h.ctx.api=async()=>({document:null,revision:0,automatic:true});
     h.ctx.renderDetail({meeting:{id:'A',state:'ready',title:'Saved',started_at_ms:1000},segments:[]});
     await new Promise(setImmediate);
     let panel=h.all().find(n=>n.className==='sharing-panel');
     if(!panel)throw Error('sharing document must have mounted');
     const ref=new WeakRef(panel);panel=null;
     h.ctx.showLive();
     for(let i=0;i<8;i++){await new Promise(setImmediate);global.gc();}
     if(ref.deref())throw Error('returning to live retained the old sharing panel');
   })().catch(error=>{console.error(error);process.exitCode=1});
 `;
 const r=spawnSync(process.execPath,['--expose-gc','-e',source],{encoding:'utf8',timeout:15000});
 assert.equal(r.status,0,r.stderr||String(r.error));
});
function render(h,segs){h.ctx.renderDetail({meeting:{id:'saved-A',title:'Synthetic long meeting',started_at_ms:1000},segments:segs});}
test('opening a long saved transcript bounds rendering work and every line remains reachable in order',()=>{
 const h=harness(),segs=segments(4001);render(h,segs);
 assert.ok(h.rowsCreated<=200,'opening must not create thousands of transcript rows');
 const seen=[];
 for(let page=0;page<21;page++){
   const body=h.document.getElementById('segments');
   for(const row of body.children)seen.push(row.children.find(n=>n.className==='words').textContent);
   const before=h.rowsCreated;h.button('Next transcript page').click();
   assert.ok(h.rowsCreated-before<=200,'a page change must have bounded rendering work');
 }
 assert.deepEqual(seen,segs.map(s=>s.text));
 assert.equal(h.button('Next transcript page').disabled,true);
 const copied=h.ctx.storedTranscriptPayload({meeting:{title:'All'},segments:segs}).text;
 assert.deepEqual(copied.match(/line \d+ 日本語 😀/g),segs.map(s=>s.text));
});
test('boundary navigation moves focus before disabling the activated control',()=>{
 const h=harness();render(h,segments(401));
 const next=h.button('Next transcript page'),previous=h.button('Previous transcript page'),field=h.button('Transcript page');
 next.focus();next.click();assert.equal(h.document.activeElement,next);
 next.click();assert.equal(next.disabled,true);assert.equal(h.document.activeElement,field);
 previous.focus();previous.click();assert.equal(h.document.activeElement,previous);
 previous.click();assert.equal(previous.disabled,true);assert.equal(h.document.activeElement,field);
});
test('page selection uses the full speech clock, validates input and retains controls for keyboard focus',()=>{
 const h=harness(),segs=segments(601),before=JSON.stringify(segs);render(h,segs);
 const field=h.all().find(n=>n['aria-label']==='Transcript page');
 assert.ok(field,'page number is keyboard accessible');
 field.value='3';field.listeners.change();
 assert.match(h.document.getElementById('segments').textContent,/00:06:40 \| 7:06:58 PM ESTS0line 400/);
 assert.equal(h.all().find(n=>n['aria-label']==='Transcript page'),field);
 const count=h.rowsCreated;field.value='NaN';field.listeners.change();assert.equal(field.value,'3');assert.equal(h.rowsCreated,count);
 field.value='999';field.listeners.change();assert.equal(field.value,'4');assert.match(h.document.getElementById('segments').textContent,/line 600/);
 h.button('Previous transcript page').click();assert.equal(field.value,'3');
 assert.equal(JSON.stringify(segs),before);
});
test('short and empty transcripts do not introduce paging and keep sorted speech-relative times',()=>{
 const h=harness();render(h,[{...segments(1)[0],start_ms:36000,text:'later'},{...segments(1)[0],text:'first'}]);
 assert.equal(h.button('Next transcript page'),undefined);
 assert.match(h.document.getElementById('segments').textContent,/00:00:00 \| 7:00:18 PM ESTS0first00:00:19 \| 7:00:37 PM ESTlater/);
 render(h,[]);assert.equal(h.document.getElementById('segments').children.length,0);
});

test('saved notes render Markdown as text and refresh after an acknowledged edit',async()=>{
  const h=harness();
  vm.runInContext(fs.readFileSync(path.join(__dirname,'../../ui/notes.js'),'utf8'),h.ctx);
  const first='# Decisions\n\n- café\n<script>alert(1)</script>\n<img src=x onerror=alert(2)>';
  let saved={revision:1,body_md:first,anchors:[]},offline=false;
  h.ctx.api=async(_,options)=>{
    if(options){
      if(offline)throw new Error('fixture offline');
      saved={...JSON.parse(options.body),revision:saved.revision+1};
    }
    return saved;
  };
  render(h,[]);await new Promise(setImmediate);
  const preview=h.all().find(n=>n.className==='note-body');
  assert.ok(preview);
  assert.ok(h.all(preview).some(n=>n.tagName==='h4' && n.textContent==='Decisions'));
  assert.ok(h.all(preview).some(n=>n.tagName==='li' && n.textContent==='café'));
  assert.match(preview.textContent,/<script>alert\(1\)<\/script>/);
  assert.match(preview.textContent,/<img src=x onerror=alert\(2\)>/);
  assert.equal(h.all(preview).some(n=>['script','img'].includes(n.tagName)),false);
  const input=h.all().find(n=>n.tagName==='textarea');
  input.value='# Updated 😀\nsecond line';input.listeners.input();
  offline=true;await input.listeners.blur();
  assert.match(preview.textContent,/Decisions/);
  offline=false;await input.listeners.blur();
  assert.equal(preview.textContent,'Updated 😀second line');
  input.value='';input.listeners.input();await input.listeners.blur();
  assert.equal(preview.textContent,'');
});

function cited(h, sources, segs = segments(450)) {
  h.ctx.renderDetail({meeting: {id: 'saved-A', title: 'Cited', started_at_ms: 1000}, segments: segs, summary_sources: sources,
    summary_md: '## Decisions\n- Ship on Friday.\nA long claim that nobody can check because nothing was cited for it.\nPlain aside.\nCited once.'});
  const body = h.all().find(n => String(n.className).split(' ').includes('summary-body'));
  return {body, line: n => body.children[n]};
}
test('a cited summary line opens its transcript line, on whichever page holds it', () => {
  const h = harness();
  const {body} = cited(h, [{line: 1, segments: [3, 4, 5, 420], missing: false, claim: true}]);
  const item = body.children[1].children[0];
  assert.match(item.textContent, /^Ship on Friday\./);
  const [near, far] = item.children.filter(n => n.tagName === 'button');
  // Neighbouring lines are one source. Times are the transcript's own.
  assert.equal(near.textContent, '00:00:03 Mic');
  assert.equal(near['aria-label'], 'Show source at 00:00:03 on the microphone track in the transcript');
  assert.equal(far.textContent, '00:07:00 System');
  far.click();
  const rows = () => h.all().filter(n => String(n.className).startsWith('segment '));
  const shown = rows().find(n => n.textContent.includes('line 420 '));
  assert.ok(shown, 'its page is shown');
  assert.equal(h.document.activeElement, shown);
  assert.ok(shown.scrolled);
  assert.match(shown.className, /source-shown/);
  near.click();
  assert.equal(rows().filter(n => /source-shown/.test(n.className)).length, 1);
  assert.match(h.document.activeElement.textContent, /line 3 /);
});
test('an uncited claim is marked, kept, and never called wrong', () => {
  const h = harness();
  const {line} = cited(h, [{line: 2, segments: [], missing: false, claim: true}, {line: 4, segments: [], missing: true, claim: true}]);
  assert.equal(line(2).className, 'ungrounded');
  assert.match(line(2).textContent, /nothing was cited for it\./);
  assert.match(line(2).textContent, /No transcript source/);
  assert.match(line(4).textContent, /Its source is no longer in this transcript/);
  assert.equal(line(3).className || '', '', 'an aside makes no claim');
});
test('a summary without recorded sources is shown as before', () => {
  const h = harness();
  for (const sources of [undefined, []]) {
    const {body} = cited(h, sources);
    assert.equal(h.all(body).filter(n => n.tagName === 'button' || n.className === 'ungrounded').length, 0);
  }
});
test('copying a summary leaves the source controls behind', () => {
  const h = harness();
  const {ctx} = h;
  cited(h, [{line: 1, segments: [3], missing: false, claim: true}, {line: 2, segments: [], missing: false, claim: true}]);
  const payload = JSON.stringify(ctx.summaryPayload({meeting: {title: 'Cited', started_at_ms: 1000}, segments: [], summary_md: 'One claim.', summary_sources: [{line: 0, segments: [], missing: false, claim: true}]}));
  assert.doesNotMatch(payload, /No transcript source|00:00:03/);
});
test('the user\u2019s own words stand out from the model\u2019s, and a screen reader hears it', () => {
  const h = harness();
  const {body} = cited(h, [{line: 0, segments: [], user_words: 1, claim: false}, {line: 1, segments: [3], user_words: 2, claim: true}]);
  const own = h.all(body).filter(n => n.className === 'own-words');
  assert.deepEqual(own.map(n => n.textContent), ['Decisions', 'Ship on']);
  assert.match(body.className, /has-own-words/);
  assert.equal(h.all(body).filter(n => n.className === 'ungrounded').length, 0);
  assert.match(body.children[1].children[0].textContent, /^Ship on Friday\./, 'no text is lost');
  assert.match(h.all().find(n => n.className === 'meta origin-key').textContent, /Your own words are in bold; the rest was written by the model/);
});
test('without the user\u2019s words nothing is marked as theirs or as the model\u2019s', () => {
  const h = harness();
  const {body} = cited(h, [{line: 1, segments: [3], user_words: 0, claim: true}]);
  assert.equal(body.className, 'summary-body');
  assert.equal(h.all().some(n => n.className === 'meta origin-key'), false);
});
test('a source names the track it was heard on', () => {
  const h = harness();
  const segs = segments(10).map((s, i) => ({...s, channel: i === 3 ? 'mic' : 'system'}));
  const {body} = cited(h, [{line: 1, segments: [3, 7], claim: true}], segs);
  const buttons = h.all(body).filter(n => n.className === 'source');
  assert.deepEqual(buttons.map(b => b.textContent), ['00:00:03 Mic', '00:00:07 System']);
  assert.equal(buttons[0]['aria-label'], 'Show source at 00:00:03 on the microphone track in the transcript');
});
test('the user\u2019s words are marked inside a quote too', () => {
  const h = harness();
  h.ctx.renderDetail({meeting: {id: 'saved-A', title: 'Quoted', started_at_ms: 1000}, segments: segments(3),
    summary_md: '> Pricing: moved to Friday', summary_sources: [{line: 0, segments: [], user_words: 1, claim: false}]});
  assert.deepEqual(h.all().filter(n => n.className === 'own-words').map(n => n.textContent), ['Pricing:']);
});
test('what a meeting cost is shown without a summary', () => {
  const h = harness();
  h.ctx.renderDetail({meeting: {id: 'saved-A', title: 'Document only', started_at_ms: 1000}, segments: segments(3), cost_micros: 186000});
  assert.ok(h.all().some(n => /^Cost: about \$0\.19/.test(n.textContent) && n.tagName === 'p'));
});
test('a recording that was cut off is listed as Interrupted',()=>{
 const h=harness();
 assert.equal(h.ctx.listMeta({state:'interrupted',duration_ms:null}),'Interrupted');
 assert.equal(h.ctx.listMeta({state:'recording',duration_ms:null}),'recording');
});
