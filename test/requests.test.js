'use strict';
const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const {join}=require('node:path');
const os=require('node:os');
const {once}=require('node:events');
const {randomBytes}=require('node:crypto');
const {processFixture,song,delay}=require('./native-fixture');
const {createModule}=require('../sdk/node');
const {studioHandlers}=require('../examples/studio/server');

const secret=()=>randomBytes(20).toString('hex');
async function studio(t) {
  const handlers=studioHandlers(), key=secret();
  const server=createModule({name:'Estudio',token:key,handlers});
  server.listen(0,'127.0.0.1');
  await once(server,'listening');
  t.after(async()=>{server.closeAllConnections();await new Promise(r=>server.close(r))});
  const origin='http://127.0.0.1:'+server.address().port;
  const call=(route,headers={},method='GET',body)=>fetch(origin+'/module/v1'+route,{method,headers:{authorization:'Bearer '+key,...headers},body});
  return {handlers,key,origin,call};
}
test('standalone SDK scopes permissions and serves exactly the requested bytes',async t=>{
  const {handlers,call}=await studio(t);
  assert.equal((await call('/',{authorization:'Bearer bad'})).status,401);
  assert.equal((await (await call('/')).json()).capabilities.requests,true);
  assert.equal((await call('/catalog/tracks?offset=-1')).status,400);
  assert.equal((await call('/metadata/tracks/t_studio',{},'POST')).status,405);
  const bytes=await call('/audio/t_studio',{range:'bytes=0-9'});
  assert.equal(bytes.status,206);
  assert.match(bytes.headers.get('content-range'),/^bytes 0-9\//);
  assert.equal((await bytes.arrayBuffer()).byteLength,10);
  assert.equal((await call('/audio/t_studio',{range:'bytes=9999999-'})).status,416);
  assert.equal((await call('/audio/t_studio',{range:'bytes=-5'},'HEAD')).headers.get('content-length'),'5');
  handlers.metadata=()=>{throw Error('private')};
  assert.ok(!(await (await call('/metadata/tracks/t_studio')).text()).includes('private'));
  assert.equal((await call('/imports',{'content-type':'application/json'},'POST',JSON.stringify({provider:'spotify',id:'https://invalid'}))).status,400);
});
test('node enforces owner and listener consent for extensions, applies revocation and preserves request revisions',
{skip:!process.env.RUST_CORE_BIN,timeout:85000}, async t=>{
  const {origin,key,handlers}=await studio(t);
  const jobs=[];
  const submit=handlers.submitRequest;
  handlers.submitRequest=args=>{jobs.push({...args,signal:undefined});return submit(args)};
  const root=await fs.mkdtemp(join(os.tmpdir(),'dm-ext-'));
  const config=join(root,'sources.json');
  await fs.writeFile(join(root,'key'),key);
  await fs.writeFile(config,JSON.stringify({version:1,external:{enabled:true},
    sources:[{id:'sample',name:'Estudio',origin,type:'http',tokenFile:'key'}]}));
  const service=await processFixture(t,root,{SOURCES_FILE:config});
  t.after(async()=>{await service.stop();await fs.rm(root,{recursive:true,force:true})});
  await song(join(root,'music','sample.flac'),'Sonido de casa');
  const ownerPass=secret(),pass=secret();
  service.cli(['user','add','admin','--admin','--password-stdin'],ownerPass+'\n');
  service.cli(['user','add','martina','--password-stdin'],pass+'\n');
  await service.start();
  const admin=(await service.login('admin',ownerPass)).data.session.token;
  const listener=(await service.login('martina',pass)).data.session.token;
  const api=(route,token)=>(body)=>service.call(route,{token,body});
  const owner=api('/admin/requests',admin),me=api('/library/requests',listener);
  const ext=(action,extra={})=>api('/library/extensions',listener)({source:'sample',track:'sample:t_studio',action,...extra});
  assert.equal((await api('/admin/requests',listener)()).status,403);
  const declared=(await owner()).data.sources.find(e=>e.id==='sample');
  assert.deepEqual(declared.declared.sort(),['imports','metadata','recommendations','requests','translation']);
  assert.equal((await ext('metadata')).status,403);
  const rule={action:'policy',source:'sample',mode:'automatic',revision:0,permissions:declared.declared};
  assert.equal((await owner({...rule,permissions:[]})).status,403);
  assert.equal((await owner(rule)).status,200);
  assert.equal((await owner(rule)).status,409);
  assert.equal((await ext('metadata')).data.producer,'Equipo de pruebas');
  assert.equal((await ext('translation',{language:'en'})).data.lyrics,'[00:00.00]One, two\n[00:02.00]Three, four');
  assert.equal((await ext('recommendations')).data.tracks[0].id,'sample:t_studio');
  const imported=await ext('imports',{provider:'spotify',id:'demo'});
  assert.equal(imported.status,200);
  assert.equal(imported.data.tracks[0].id,undefined);
  assert.equal((await ext('imports',{provider:'spotify',id:'https://invalid'})).status,400);
  const track=imported.data.tracks[0];
  const want={action:'create',source:'sample',song:{...track,id:'private:one',path:'private'},note:'private'};
  const manual=(await me(want)).data;
  assert.equal(manual.status,'pending');
  assert.equal((await me(want)).data.id,manual.id);
  assert.equal((await owner({action:'dispatch',id:manual.id,revision:1})).status,403);
  assert.equal((await api('/library/requests',admin)()).data.items.length,0);
  assert.equal((await me({action:'approve',id:manual.id,revision:1})).status,403);
  assert.equal((await owner({action:'approve',id:manual.id,revision:1})).data.revision,2);
  assert.equal((await owner({action:'reject',id:manual.id,revision:1})).status,409);
  assert.equal((await owner({action:'ready',id:manual.id,revision:2,resource:'sample:t_studio',kind:'track'})).status,200);
  assert.equal((await me()).data.unread,1);
  assert.equal((await me({action:'read',id:manual.id,revision:3})).status,200);
  assert.equal((await me()).data.unread,0);
  assert.equal(jobs.length,0);
  const automatic=(await me({...want,consent:true})).data;
  assert.equal(automatic.status,'approved');
  for(let n=0;n<150;n++){
    const state=(await me()).data.items.find(v=>v.id===automatic.id);
    if(state?.status==='ready')break;
    await delay(50);
  }
  assert.equal(jobs.length,1);
  assert.ok(!JSON.stringify(jobs).includes('private'));
  assert.ok(!JSON.stringify(jobs).includes('martina'));
  assert.equal((await me()).data.items.find(v=>v.id===automatic.id).resource,'sample:t_studio');
  // Acknowledged jobs resume by GET, never by a second POST.
  let entered=0,polls=0;
  handlers.submitRequest=({id})=>{entered++;return {id,status:'processing'}};
  handlers.requestStatus=({id})=>{polls++;return {id,status:'ready',trackId:'t_studio'}};
  const again=(await me({...want,consent:true})).data;
  for(let n=0;n<120;n++){
    if((await me()).data.items.find(s=>s.id===again.id)?.status==='processing')break;
    await delay(50);
  }
  assert.equal(entered,1);
  assert.equal((await me()).data.items.find(s=>s.id===again.id).acknowledged,true);
  await service.stop();
  const {DatabaseSync}=require('node:sqlite');
  const db=new DatabaseSync(join(root,'core.sqlite'));
  db.prepare('UPDATE music_requests SET next_try=0 WHERE id=?').run(again.id);
  db.close();
  await service.start();
  for(let n=0;n<120;n++){
    if((await me()).data.items.find(s=>s.id===again.id)?.status==='ready')break;
    await delay(50);
  }
  assert.equal(polls,1);
  assert.equal(entered,1);
  assert.equal((await me()).data.items.find(s=>s.id===again.id).resource,'sample:t_studio');
  assert.equal((await owner({...rule,mode:'off',revision:1,permissions:[]})).status,200);
  assert.equal((await me(want)).status,403);
  assert.equal((await ext('metadata')).status,403);
  await service.stop();await service.start();
  assert.equal((await me()).data.items.length,3);
  assert.equal((await ext('metadata')).status,403);
});
