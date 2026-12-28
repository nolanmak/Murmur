// Provisioning never changes the saved speech policy or starts on selection.
globalThis.FOTWModels = { mount(parent, api, summary=false) {
  const make=(tag,value,id)=>{const n=document.createElement(tag);if(value)n.textContent=value;if(id)n.id=summary?'summary-'+id:id;return n;};
  const root=make('section','','model-setup');root.className='model-setup';root.hidden=true;parent.appendChild(root);
  root.appendChild(make('h3',summary?'Download a local summary model':'Install a speech model'));
  root.appendChild(make('p',summary?'Download the pinned model and runtime together. On-device summaries require runtime qualification before use.':'Download explicitly while online, or import a file already on this Mac. Stop recording before setup. Installing a file does not change your speech mode or start transcription.','model-explanation'));
  const host=root.appendChild(make('p','','model-host'));host.hidden=!summary;
  const label=root.appendChild(make('label',summary?'Summary model':'Model tier'));label.className='gh-field';
  const choice=label.appendChild(make('select','','model-choice'));
  const fit=root.appendChild(make('p','','model-fit'));fit.hidden=!summary;
  const metadata=root.appendChild(make('p','','model-metadata'));metadata.className='model-metadata';
  const license=root.appendChild(make('a','Read the pinned model license'));license.target='_blank';license.rel='noopener noreferrer';
  const actions=root.appendChild(make('div'));actions.className='model-actions';
  const download=actions.appendChild(make('button','Download selected model','model-download'));
  const pathLabel=root.appendChild(make('label','Full path to a local model file'));pathLabel.className='gh-field';
  const path=pathLabel.appendChild(make('input','','model-import-path'));path.type='text';path.maxLength=4096;path.autocomplete='off';path.spellcheck=false;
  const importButton=root.appendChild(make('button','Verify and import local file','model-import'));
  pathLabel.hidden=importButton.hidden=summary;
  const progress=root.appendChild(make('progress','','model-progress'));progress.setAttribute('aria-label','Model setup bytes');progress.hidden=true;
  const message=root.appendChild(make('p','Loading model catalog…','model-status'));message.setAttribute('role','status');
  const controls=root.appendChild(make('div'));controls.className='model-actions';
  const cancel=controls.appendChild(make('button','Cancel setup','model-cancel'));
  const refresh=controls.appendChild(make('button','Refresh setup status','model-refresh'));
  for(const button of [download,importButton,cancel,refresh])button.type='button';
  // Sizes as macOS states memory. Nothing here is rounded up to look better.
  const gb=bytes=>Math.round(bytes/2**30*10)/10+' GB';
  const fits={estimated:'may fit (estimated)',not_now:'not enough free memory now',too_large:'too large for this Mac',no_disk_space:'not enough disk space',unknown:'fit unknown'};
  function describeHost(h) {
    if(!h){host.textContent='';return;}
    const known=[h.physical_bytes&&gb(h.physical_bytes)+' of memory',h.available_bytes&&gb(h.available_bytes)+' free now',
      h.budget_bytes&&'up to '+gb(h.budget_bytes)+' for a model',h.disk_bytes&&gb(h.disk_bytes)+' of free disk space',h.macos_version&&'macOS '+h.macos_version].filter(Boolean);
    const best=models.find(m=>m.name===h.recommended);
    host.textContent=(best?best.model+' is recommended for this Mac.':
      'No on-device model has passed Murmur’s quality checks yet, so none is recommended. You can download one to try it.')+
      ' This Mac: '+known.join(', ')+'.'+(h.refusal?' No model can run now: '+h.refusal+'.':'');
  }
  function describeFit(m) {
    const memory=gb(m.required_memory_bytes||0);
    if(m.installed)return 'Installed, not loaded. A model is loaded for each summary and released afterwards. To use it, run: fotwd engine local --model '+m.name;
    switch(m.fit) {
      case 'estimated':return 'Estimated to fit: needs about '+memory+' of memory. Not tested on this Mac.';
      case 'not_now':return 'This model needs about '+memory+' of memory, more than is free now. Close other apps before using it, or choose a smaller model.';
      case 'too_large':return 'This model needs about '+memory+' of memory, more than this Mac can give a model. Choose a smaller one.';
      case 'no_disk_space':return 'This model needs '+gb(m.required_free_bytes)+' of free disk space to install.';
      default:return 'Whether this model fits cannot be judged now. It needs about '+memory+' of memory.';
    }
  }
  const barred=m=>summary&&(m?.installed||['too_large','no_disk_space'].includes(m?.fit));
  let current=null,otherRunning=false,models=[],catalog='',busy=false,confirmed=false,sequence=0,timer=false;
  function paint() {
    const running=current?.worker_running===true,known=models.some(m=>m.name===choice.value);
    download.disabled=busy||!confirmed||running||otherRunning||!known||barred(models.find(m=>m.name===choice.value));
    importButton.disabled=summary||download.disabled;
    choice.disabled=busy||running||otherRunning;path.disabled=busy||running||otherRunning;
    cancel.hidden=!running;cancel.disabled=busy||!confirmed||['stopping','installing','verified'].includes(current?.phase);
    refresh.disabled=busy;
  }
  function describe() {
    const m=models.find(m=>m.name===choice.value);
    fit.textContent=m&&summary?describeFit(m):'';
    metadata.textContent=!m?'':summary?
      `${m.model} · ${m.quantization} · ${m.model_license}\nllama.cpp ${m.runtime_version} · ${m.runtime_license}\nReads up to ${m.context_tokens} tokens at once, its answer of up to ${m.output_tokens} included; longer meetings are read in parts\nDownload: ${m.bytes} bytes\nFresh free-space requirement: ${m.required_free_bytes} bytes (including unpack and 2 GiB reserve)\nDestination: ${m.destination}\nSources:\n${m.sources.join('\n')}`:
      `${m.name} · ${m.description} · ${m.bytes} bytes · ${m.license}\nRevision: ${m.revision}\nSHA-256: ${m.sha256}\n${m.present?'File present; contents and native readiness are checked before use.':'File not installed in this library.'}`;
    const safe=m?.license_url?.startsWith('https://');license.hidden=!safe;if(safe)license.href=m.license_url;
    download.textContent=m?'Download '+m.bytes+' bytes':'Download selected model';paint();
  }
  function poll() {
    if(timer||root.isConnected===false)return;
    timer=true;setTimeout(async()=>{timer=false;if(root.isConnected!==false&&!busy)await load();},1000);
  }
  function render(state) {
    const listed=summary?state.summary_models:state.models;
    models=Array.isArray(listed)?(summary?listed.map(m=>({...m,name:m.model_id,description:m.model,bytes:m.download_bytes})):listed):[];
    root.hidden=summary&&models.length===0;
    current=Boolean(state.job?.summary)===summary?state.job:null;
    otherRunning=!current&&state.job?.worker_running===true;
    if(summary)describeHost(state.summary_host);
    // Free memory moves all the time; only what the list shows redraws it.
    const title=model=>summary?model.name+' · '+gb(model.bytes)+' · '+(model.installed?'installed':fits[model.fit]||fits.unknown)+
      (model.name===state.summary_host?.recommended?' · recommended':''):model.name+' · '+model.description;
    const next=JSON.stringify(models.map(title));
    if(catalog!==next) {
      const selected=choice.value;while(choice.firstChild)choice.removeChild(choice.firstChild);
      for(const model of models){const option=make('option',title(model));option.value=model.name;choice.appendChild(option);}
      choice.value=models.some(m=>m.name===selected)?selected:models.find(m=>m.name==='small.en')?.name||models[0]?.name||'';catalog=next;
    }
    describe();
    const labels={idle:'Choose a model and explicitly download or import it.',checking:'Checking existing model files…',transferring:'Transferring model bytes…',verifying:'Verifying model size and SHA-256…',installing:'Installing the verified model…',verified:'Model file verified. Select its name above and Save transcription. Native readiness is checked before Start.',stopping:'Waiting for setup IO to finish before retrying.',cancelled:'Setup cancelled. You can retry.',failed:'Setup failed. Refresh and retry; check available disk space and the selected file.'};
    message.textContent=otherRunning?'Another model setup is running.':current?.message||
      (summary&&(!current||current.phase==='idle')?'Choose a package to download.':labels[current?.phase])||
      (!current?labels.idle:'Unknown setup status. Refresh before trying again.');
    if(current?.worker_running&&current.phase==='verified')message.textContent='Model file verified; finishing setup cleanup…';
    if(current?.model)message.textContent=current.model+" · "+message.textContent;
    progress.hidden=!current?.worker_running;
    if(current?.total>0){progress.max=current.total;progress.value=Math.min(current.total,Math.max(0,current.bytes||0));if(current.worker_running)message.textContent+=' '+progress.value+' / '+current.total+' bytes.';}
    if(current?.worker_running||otherRunning)poll();paint();
  }
  async function load(action,body) {
    if(root.isConnected===false||busy)return;
    const seq=++sequence;if(action){busy=true;paint();}
    try {
      const state=await api('/api/models'+(action?'/'+action:''),action?{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify(body)}:undefined);
      if(seq!==sequence||root.isConnected===false)return;
      confirmed=true;render(state);
    } catch(error) {
      if(seq!==sequence||root.isConnected===false)return;
      confirmed=false;root.hidden=error.status===404;
      message.textContent=(typeof error.code==='string'?error.code.slice(0,500)+' ':'')+'Setup status could not be confirmed. Refresh setup status before another action.';
    } finally {if(seq===sequence){busy=false;paint();if(current?.worker_running||otherRunning)poll();}}
  }
  choice.addEventListener('change',describe);
  download.addEventListener('click',()=>{
    if(download.disabled)return;
    const selected=models.find(model=>model.name===choice.value);
    return load('install',summary?
      {source:'summary_download',model:selected.name,bundle_sha256:selected.bundle_sha256}:
      {source:'download',model:selected.name});
  });
  importButton.addEventListener('click',()=>{if(!importButton.disabled)return load('install',{source:'import',model:choice.value,path:path.value});});
  cancel.addEventListener('click',()=>{
    if(cancel.disabled||!current?.worker_running)return;
    message.textContent='Requesting cancellation…';
    return load('cancel',{job_id:current.id});
  });
  refresh.addEventListener('click',()=>load());
  paint();load();return root;
}};
