const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const path = require('node:path');
function harness() {
  const nodes = new Map();
  const node = id => {
    if (!nodes.has(id)) nodes.set(id,{checked:false,disabled:false,hidden:false,open:false,textContent:'',value:'',addEventListener(){}});
    return nodes.get(id);
  };
  const ctx = vm.createContext({document:{getElementById:node},window:{location:{search:''}},URLSearchParams,localStorage:{getItem:()=>null}});
  vm.runInContext(fs.readFileSync(path.join(__dirname,'../../ui/app.js'),'utf8'),ctx);
  return {ctx,node};
}
test('unset lifetime is shown as blocking Start and is not prefilled with a guess',()=>{
  const {ctx,node}=harness();ctx.renderRetentionSettings({meeting_days:null,error:null});
  assert.equal(node('retention-settings').hidden,false);
  assert.equal(node('retention-days').value,'');
  assert.match(node('retention-summary').textContent,/not set/);
  assert.match(node('retention-status').textContent,/before you can record/);
});
test('saved lifetime renders and warns the whole meeting is deleted',()=>{
  const {ctx,node}=harness();ctx.renderRetentionSettings({meeting_days:1826,error:null});
  assert.equal(node('retention-days').value,'1826');
  assert.match(node('retention-summary').textContent,/1826 days/);
  assert.match(node('retention-disclosure').textContent,/transcript/);
});
test('save posts a whole number of days',async()=>{
  const {ctx,node}=harness();ctx.renderRetentionSettings({meeting_days:null,error:null});
  node('retention-days').value='1826';
  ctx.api=async(url,options)=>{assert.equal(url,'/api/settings/retention');assert.deepEqual(JSON.parse(options.body),{meeting_days:1826});return {meeting_days:1826,error:null};};
  await ctx.onRetentionSave();
  assert.match(node('retention-summary').textContent,/1826 days/);
});
test('zero, fractional or blank days are refused without a request',async()=>{
  for (const bad of ['', '0', '-3', '2.5', 'abc']) {
    const {ctx,node}=harness();ctx.renderRetentionSettings({meeting_days:null,error:null});
    node('retention-days').value=bad;
    let called=false;ctx.api=async()=>{called=true;return {};};
    await ctx.onRetentionSave();
    assert.equal(called,false,bad);
    assert.match(node('retention-status').textContent,/whole number/,bad);
  }
});
test('transport failure keeps the draft and says the save is unconfirmed',async()=>{
  const {ctx,node}=harness();ctx.renderRetentionSettings({meeting_days:null,error:null});
  node('retention-days').value='30';
  ctx.api=async()=>{throw new Error('offline')};await ctx.onRetentionSave();
  assert.equal(node('retention-days').value,'30');
  assert.match(node('retention-status').textContent,/could not be confirmed/);
});
test('a Start refused for missing lifetime opens the retention setting',()=>{
  const {ctx,node}=harness();ctx.renderRetentionSettings({meeting_days:null,error:null});
  ctx.revealRetentionIfNeeded('Choose how long to keep meetings in Settings → Meeting retention before recording.');
  assert.equal(node('settings-panel').open,true);
  assert.equal(node('retention-settings').open,true);
  const other=harness();other.ctx.revealRetentionIfNeeded('confirm that everyone consented before recording');
  assert.equal(other.node('retention-settings').open,false);
});
