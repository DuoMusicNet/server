'use strict';
const {test}=require('node:test');
const assert=require('node:assert/strict');
const {randomBytes}=require('node:crypto');
const path=require('node:path');
const os=require('node:os');
const fs=require('node:fs/promises');
const {request,processFixture,delay,song}=require('./native-fixture');
const options={skip:!process.env.RUST_CORE_BIN};

test('API-only setup, stable IDs, incremental scans, search and duplicate M3U positions',options,async t=>{
  const dir=await fs.mkdtemp(path.join(os.tmpdir(),'dm-index-'));
  const server=await processFixture(t,dir);
  t.after(async()=>{await server.stop();await fs.rm(dir,{recursive:true,force:true})});
  const first=path.join(dir,'music','A.flac'),second=path.join(dir,'music','B.flac');
  const release=['-metadata','musicbrainz_albumid=3a5ccdea-d0ed-42ae-8e00-e707fb9ce739'];
  await song(first,'Días de sol',release);
  await song(second,'Días de sol 2',['-metadata','musicbrainz_albumid=184a545f-cea4-4bd0-89a6-8a22ff425dd6']);
  await fs.writeFile(path.join(dir,'music','Sesión.m3u8'),'A.flac\nB.flac\nA.flac\n');
  await server.start();
  assert.equal(server.cli(['--healthcheck']),'');
  const root=await request(server.origin,'/');
  assert.equal(root.status,200);
  assert.equal(root.data.service,'music');
  const capabilities=(await server.call('')).data.capabilities;
  assert.equal(capabilities.adminApi,true);
  assert.equal(capabilities.adminPortal,false);
  assert.equal(capabilities.webClient,false);
  for(const name of ['/manage','/manage/','/_dm/app.js','/_dm/admin.css','/_dm/admin.js','/v1/community/home','/v1/auth/login']){
    const res=await request(server.origin,name);
    assert.equal(res.status,404,name);
  }
  assert.throws(()=>server.cli(['accounts','--capabilities']));
  assert.equal((await server.call('')).data.needsSetup,true);
  const credentials={username:'root',password:randomBytes(18).toString('hex')};
  assert.equal((await server.call('/setup',{body:{...credentials,code:'missing'}})).status,403);
  const code=server.cli(['setup-code']).trim();
  assert.equal((await server.call('/setup',{body:{...credentials,code}})).status,200);
  assert.equal((await server.call('/setup',{body:{...credentials,code}})).status,409);
  assert.equal((await server.call('')).data.needsSetup,false);
  const {token}=(await server.login(credentials.username,credentials.password)).data.session;
  const get=async route=>{const r=await server.call(route,{token});assert.equal(r.status,200,route);return r.data};
  async function scan(confirm=false){
    const r=await server.call('/admin/scan'+(confirm?'?allowEmpty=true':''),{token,body:{}});
    assert.equal(r.status,202);
    for(let i=0;i<200;i++){
      const s=await get('/admin/scan');
      if(!s.scanning)return s;
      await delay(20);
    }
    throw Error('Scan did not complete');
  }
  const tracks=(await get('/catalog/tracks')).items;
  assert.equal(tracks.length,2);
  assert.notEqual(tracks[0].albumId,tracks[1].albumId);
  assert.equal((await get('/catalog/albums')).total,2);
  assert.equal((await get('/catalog/playlists')).items[0].trackCount,3);
  assert.equal((await get('/catalog/search?q=IAS%20SO')).tracks.length,2);
  assert.equal((await get('/catalog/search?q=dia%20sol%202')).tracks.length,1);
  assert.equal((await get('/catalog/search?q=%22')).tracks.length,0);
  assert.equal((await scan()).lastScan.probed,0);
  assert.deepEqual((await get('/catalog/tracks')).items,tracks);
  const {id}=tracks[0];
  const saved=await server.call('/library/favorites/'+id,{method:'PUT',token,body:{track:{id}}});
  assert.equal(saved.status,200);
  const renamed=path.join(dir,'music','C.flac');
  await fs.rename(first,renamed);
  await scan();
  assert.equal((await get('/catalog/tracks/'+id)).id,id);
  assert.equal((await get('/library')).favorites[0].track.id,id);
  assert.equal((await server.call('/audio/'+id,{token})).status,200);
  await server.stop();await server.start();
  assert.equal((await get('/catalog/tracks/'+id)).id,id);
  await fs.unlink(renamed);await fs.unlink(second);
  assert.equal((await scan()).error,'EMPTY_ROOT_CONFIRMATION_REQUIRED');
  assert.equal((await get('/catalog/tracks')).total,2);
  assert.equal((await scan(true)).lastScan.tracks,0);
  assert.equal((await get('/catalog/tracks')).total,0);
});

test('native module-only and empty modes do not touch an absent music directory or disabled token',options,async t=>{
  const dir=await fs.mkdtemp(path.join(os.tmpdir(),'dm-switch-'));
  const cfg=path.join(dir,'config.json');
  await fs.writeFile(cfg,JSON.stringify({version:1,library:{enabled:false},defaultSource:'absent',
    sources:[{id:'absent',type:'http',origin:'invalid',tokenFile:'does-not-exist'}]}));
  const service=await processFixture(t,dir,{SOURCES_FILE:cfg});
  t.after(async()=>{await service.stop();await fs.rm(dir,{recursive:true,force:true})});
  await service.start();
  const r=await service.call('');
  assert.deepEqual(r.data.sources,[]);assert.equal(r.data.defaultSource,null);
  assert.equal(r.data.capabilities.localFiles,false);
  assert.equal(r.data.configuration.external.enabled,false);
  assert.equal((await fs.readdir(dir)).some(s=>s.startsWith('catalog-')),false);
});

test('native library writes survive retries, lost catalog entries and concurrent clients', options, async t => {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'dm-retry-'));
  const server = await processFixture(t, dir);
  t.after(async () => { await server.stop(); await fs.rm(dir, {recursive:true, force:true}); });
  const a = path.join(dir,'music','uno.flac'), b = path.join(dir,'music','dos.flac');
  await song(a,'Uno'); await song(b,'Dos');
  const list = path.join(dir,'music','favoritas.m3u');
  await fs.writeFile(list,'uno.flac\ndos.flac\n');
  const pass = randomBytes(20).toString('hex');
  server.cli(['user','add','tester','--admin','--password-stdin'],pass+'\n');
  await server.start();
  const auth = (await server.login('tester',pass)).data;
  for (const origin of ['null', 'https://other.invalid']) {
    assert.equal((await server.call('/auth/logout', {token: auth.session.token, headers:{Origin:origin}, body:{}})).status,403);
  }
  const token = auth.session.token;
  const call = (path, body, method) => server.call(path,{token,body,method});
  const tracks = (await call('/catalog/tracks')).data.items;
  const id = (await call('/catalog/playlists')).data.items[0].id;
  const create = {name:'Trabajo',requestId:require('node:crypto').randomUUID(),accountId:auth.user.id,tracks:[tracks[1],tracks[0],tracks[1]]};
  const responses = await Promise.all(Array.from({length:6},()=>call('/library/playlists',create)));
  for (const r of responses) {
    assert.equal(r.status,201);
    assert.deepEqual(r.data,responses[0].data);
  }
  assert.equal(responses[0].data.rev,1);
  assert.deepEqual(responses[0].data.playlist.tracks.map(v=>v.track.id),[tracks[1].id,tracks[0].id]);
  assert.equal((await call('/library/playlists',{...create,accountId:'other'})).data.error,'ACCOUNT_CHANGED');
  assert.equal((await call('/library/playlists',{...create,name:'Distinta'})).data.error,'REQUEST_ID_CONFLICT');
  assert.equal((await call('/library/playlists',{...create,requestId:'bad'})).status,400);
  const old = {source:'android',deviceId:'one',favorites:tracks};
  assert.equal((await call('/library/import',old)).data.favoritesAdded,2);
  assert.equal((await call('/library/saved-playlists/'+id,{},'PUT')).status,200);
  const summary=await call('/library');
  assert.equal(summary.data.savedPlaylists[0].trackCount,2);
  const check='/library?rev='+summary.data.rev+'&catalogRev='+summary.data.catalogRev;
  assert.equal((await call(check)).status,304);
  assert.equal((await server.call('/library',{token,headers:{'If-None-Match':summary.headers.get('etag')}})).status,304);
  await fs.rm(b);
  await fs.writeFile(list,'uno.flac\n');
  assert.equal((await call('/admin/scan',{})).status,202);
  for(let i=0;i<200&&(await call('/admin/scan')).data.scanning;i++)await delay(15);
  const changed=await call(check);
  assert.equal(changed.status,200);
  assert.equal(changed.data.rev,summary.data.rev);
  assert.notEqual(changed.data.catalogRev,summary.data.catalogRev);
  assert.equal(changed.data.savedPlaylists[0].trackCount,1);
  assert.equal(changed.data.favorites.length,2);
  assert.equal(changed.data.playlists.length,1);
  assert.equal((await call('/library/playlists',create)).data.playlist.id,responses[0].data.playlist.id);
  assert.equal((await call('/library/import',old)).data.alreadyImported,true);
  assert.equal((await call('/library')).data.rev,summary.data.rev);
});

test('revoking a session stops an in-flight audio transfer, including bytes after backpressure', options, async t => {
  const dir=await fs.mkdtemp(path.join(os.tmpdir(),'dm-revoke-'));
  const server=await processFixture(t,dir);
  t.after(async()=>{ await server.stop(); await fs.rm(dir,{recursive:true,force:true}); });
  const file=path.join(dir,'music','long.flac');
  await song(file,'Long');
  // Sparse padding keeps a local TCP connection open past the authorization interval.
  const length=64*1024*1024;
  await fs.truncate(file,length);
  const pass=randomBytes(20).toString('hex');
  server.cli(['user','add','listener','--password-stdin'],pass+'\n');
  await server.start();
  const token=(await server.login('listener',pass)).data.session.token;
  const track=(await server.call('/catalog/tracks',{token})).data.items[0];
  const res=await fetch(server.base+'/audio/'+track.id,{
    headers:{authorization:'Bearer '+token}, signal:AbortSignal.timeout(15000)
  });
  assert.equal(res.status,200);
  assert.equal(Number(res.headers.get('content-length')),length);
  const reader=res.body.getReader();
  let bytes=(await reader.read()).value.length;
  assert.equal((await server.call('/auth/logout',{token,body:{}})).status,200);
  await delay(2250);
  await assert.rejects(async()=>{
    while(true){
      const part=await reader.read();
      if(part.done)break;
      bytes+=part.value.length;
    }
  }, e=>e.name!=='TimeoutError');
  assert.ok(bytes<length);
});
