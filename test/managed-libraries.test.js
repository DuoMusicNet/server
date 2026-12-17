'use strict';
const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const {join}=require('node:path');
const os=require('node:os');
const {randomBytes}=require('node:crypto');
const {execFileSync}=require('node:child_process');
const {processFixture,delay,song}=require('./native-fixture');
const options={skip:!process.env.RUST_CORE_BIN,timeout:65000};

async function setup(t,managed=true){
  const dir=await fs.realpath(await fs.mkdtemp(join(os.tmpdir(),'dm-folders-')));
  const storage=join(dir,'storage'),base=join(storage,'libraries'),music=join(storage,'music');
  await fs.mkdir(music,{recursive:true});
  await fs.mkdir(base);
  const service=await processFixture(t,join(dir,'state'),{MUSIC_DIR:music,LIBRARY_BASE_DIR:base,
    ...(managed?{DUOMUSIC_LIBRARY_HOME:storage}:{})});
  t.after(async()=>{await service.stop();await fs.rm(dir,{force:true,recursive:true})});
  const pass=randomBytes(18).toString('base64url');
  for(const name of ['admin','guest'])service.cli(['user','add',name,...(name==='admin'?['--admin']:[]),'--password-stdin'],pass+'\n');
  await service.start();
  const login=async name=>(await service.login(name,pass)).data.session.token;
  const admin=await login('admin'),guest=await login('guest');
  const op=(route,body,method,token=admin)=>service.call('/admin/'+route,{body,method,token});
  const list=async()=> (await op('sources')).data;
  const create=async(name,props={})=>op('sources',{type:'local',revision:(await list()).revision,name,createFolder:true,...props});
  const start=(source,name,size,token=admin)=>op('uploads',{source,name,size},'POST',token);
  const put=async(id,offset,body,token=admin)=>{
    const res=await fetch(service.base+'/admin/uploads/'+id+'/'+offset,{method:'PUT',body,
      headers:{'content-type':'application/octet-stream',authorization:'Bearer '+token}});
    return {status:res.status,data:await res.json()};
  };
  return {dir,service,base,music,op,list,create,start,put,login,admin,guest};
}

test('library creation, uploads, scanning, persistence and removal without data loss',options,async t=>{
  const {dir,service,base,music,op,list,create,start,put,login,guest}=await setup(t);
  const initial=await list();
  assert.equal(initial.canCreateFolders,true);
  assert.equal(initial.folderBase,base);
  assert.equal(initial.items[0].uploadDir,join(music,'Subidas'));
  assert.equal((await op('sources',{type:'local',name:'Guest',revision:initial.revision,createFolder:true},'POST',guest)).status,403);
  const added=await create('Discos de jazz',{default:true});
  assert.equal(added.status,200,added.data.error);
  const library=added.data.items.find(i=>i.name==='Discos de jazz');
  assert.equal(library.isDefault,true);
  assert.equal(library.musicDir,join(base,'Discos de jazz'));
  assert.equal(library.uploadDir,join(base,'Discos de jazz','Subidas'));
  assert.equal((await create('Discos de jazz')).status,409);
  assert.equal((await op('sources',{type:'local',name:'Stale',revision:initial.revision,createFolder:true})).status,409);
  assert.deepEqual(await fs.readdir(base),['Discos de jazz']);
  const wav=join(dir,'synthetic.wav');
  execFileSync('ffmpeg',['-v','error','-nostdin','-f','lavfi','-i','anullsrc=r=44100:cl=stereo:d=14','-metadata','title=Una pista','-c:a','pcm_s16le',wav]);
  const data=await fs.readFile(wav);
  const name='Canción de prueba.wav';
  assert.equal((await start(library.id,name,data.length,guest)).status,403);
  const transfer=await start(library.id,name,data.length);
  assert.equal(transfer.status,200,transfer.data.error);
  const {id,chunkSize}=transfer.data;
  assert.ok(data.length>chunkSize);
  assert.equal((await put(id,0,data.subarray(0,40),await login('admin'))).status,410);
  assert.equal((await put(id,0,data.subarray(0,40),guest)).status,403);
  assert.equal((await put(id,2,data.subarray(0,40))).status,400);
  const first=data.subarray(0,chunkSize);
  assert.equal((await put(id,0,first)).data.received,chunkSize);
  assert.equal((await put(id,0,first)).data.received,chunkSize);
  assert.equal((await put(id,0,Buffer.alloc(chunkSize))).status,400);
  assert.equal((await start(library.id,name,data.length)).status,409);
  assert.equal((await fs.readdir(library.uploadDir)).filter(n=>!n.startsWith('.')).length,0);
  for(let offset=chunkSize;offset<data.length;offset+=chunkSize){
    const r=await put(id,offset,data.subarray(offset,offset+chunkSize));
    assert.equal(r.status,200,r.data.error);
    assert.equal(r.data.complete,offset+chunkSize>=data.length);
  }
  assert.deepEqual(await fs.readdir(library.uploadDir),[name]);
  assert.ok(data.equals(await fs.readFile(join(library.uploadDir,name))));
  assert.equal((await start(library.id,name,data.length)).data.error,'FILE_EXISTS');
  for(let i=0;i<100;i++){
    const current=(await list()).items.find(s=>s.id===library.id);
    if(!current.scan.scanning&&current.scan.lastScan?.tracks===1)break;
    await delay(50);
  }
  const tracks=await service.call('/catalog/tracks?source='+library.id,{token:guest});
  assert.equal(tracks.data.items[0].title,'Una pista');
  const media=await service.call('/audio/'+tracks.data.items[0].id+'?download=1',{token:guest});
  assert.ok(data.equals(media.data));
  await service.stop();await service.start();
  assert.equal((await list()).defaultSource,library.id);
  const removed=await op('sources/'+library.id,{revision:(await list()).revision},'DELETE');
  assert.equal(removed.status,200);
  assert.ok(data.equals(await fs.readFile(join(library.uploadDir,name))));
  const picker=(await op('folders')).data.items;
  assert.equal(picker[0].name,'Discos de jazz');
  const reattach=await op('sources',{type:'local',name:'Jazz',folder:picker[0].key,revision:removed.data.revision});
  assert.equal(reattach.status,200);
  assert.equal(reattach.data.items.find(s=>s.name==='Jazz').id,library.id);
});

test('reject invalid audio, unsafe paths and collisions, preserve unrelated files',options,async t=>{
  const {dir,base,music,create,op,list,start,put}=await setup(t);
  const path=join(dir,'safe.flac');
  await song(path,'Test audio');
  const audio=await fs.readFile(path);
  for(const name of ['../test','.hidden','other/name','a\\b','..']){
    assert.notEqual((await create(name)).status,200);
  }
  await fs.mkdir(join(base,'Existing'));
  assert.equal((await create('Existing')).data.error,'FOLDER_EXISTS');
  assert.deepEqual(await fs.readdir(base),['Existing']);
  assert.equal((await create('Restricted',{musicDir:dir})).status,403);
  for(const name of ['../test.mp3','.hidden.ogg','a\\b.flac','note.mp3.sh','mix.m3u','a/audio.flac']){
    assert.equal((await start('local',name,100)).status,400);
  }
  assert.equal((await start('local','a.flac',0)).status,400);
  assert.equal((await start('local','a.flac',1024**3)).status,413);
  const uploads=join(music,'Subidas');
  const external=join(dir,'outside');
  await fs.mkdir(external);
  await fs.symlink(external,uploads);
  assert.notEqual((await start('local','bad.flac',12)).status,200);
  assert.deepEqual(await fs.readdir(external),[]);
  await fs.unlink(uploads);
  const fake=(await start('local','fake.flac',5)).data;
  assert.equal((await put(fake.id,0,Buffer.from('hello'))).status,422);
  const cancel=(await start('local','cancel.flac',audio.length)).data;
  assert.equal((await put(cancel.id,0,audio.subarray(0,80))).status,200);
  assert.equal((await op('uploads/'+cancel.id,undefined,'DELETE')).status,200);
  assert.deepEqual(await fs.readdir(uploads),[]);
  const occupied=(await start('local','busy.flac',audio.length)).data;
  await fs.writeFile(join(uploads,'busy.flac'),'Original');
  assert.equal((await put(occupied.id,0,audio)).data.error,'FILE_EXISTS');
  assert.equal(await fs.readFile(join(uploads,'busy.flac'),'utf8'),'Original');
  const disable=(await start('local','disabled.flac',audio.length)).data;
  const answer=await op('sources/local',{revision:(await list()).revision,enabled:false},'PATCH');
  assert.equal(answer.status,200);
  assert.notEqual((await put(disable.id,0,audio)).status,200);
  assert.deepEqual(await fs.readdir(uploads),['busy.flac']);
});

test('existing read-only media roots keep their policy',options,async t=>{
  const {music,list,create,start}=await setup(t,false);
  assert.equal((await list()).canCreateFolders,false);
  assert.equal((await create('Should not exist')).status,403);
  assert.equal((await start('local','foo.mp3',100)).status,403);
  assert.deepEqual(await fs.readdir(music),[]);
});

test('verified disk move keeps favorite, playlist and media IDs, blocks a changed target, resumes after restart',options,async t=>{
  const {music,base,service,op,list,admin,guest,start}=await setup(t);
  const target=join(base,'SSD');
  await fs.mkdir(target);
  await song(join(music,'uno.flac'),'Primera');
  await song(join(music,'dos.flac'),'Segunda');
  await fs.writeFile(join(music,'viaje.m3u'),'uno.flac\ndos.flac\nuno.flac\n');
  const current=async()=>(await list()).items.find(s=>s.id==='local');
  const done=async()=>{
    for(let i=0;i<300;i++){
      const s=await current();
      if(!s.scan.scanning)return s;
      await delay(25);
    }
    throw Error('relocation still busy');
  };
  const submit=async(action,more={},who=admin)=>op('relocation',{action,source:'local',revision:(await list()).revision,...more},'POST',who);
  const run=async(action,more={})=>{
    const reply=await submit(action,more);
    assert.equal(reply.status,200,reply.data.error);
    return (await done()).scan.relocation;
  };
  const api=(path,body,method)=>service.call(path,{body,method,token:admin});
  await op('scan',{});await done();
  const songs=(await api('/catalog/tracks')).data.items;
  assert.equal(songs.length,2);
  const first=songs.find(t=>t.title==='Primera');
  const stored=(await api('/library/playlists',{name:'Ruta',tracks:songs})).data.playlist;
  assert.ok(stored.id);
  assert.equal((await api('/library/import',{source:'android',deviceId:'setup',favorites:[first]})).status,200);
  const fileList=(await api('/catalog/playlists')).data.items[0];
  const folder=(await op('folders')).data.items.find(s=>s.name==='SSD').key;
  assert.equal((await submit('prepare',{},guest)).status,403);
  assert.notEqual((await submit('prepare',{musicDir:target})).status,200);
  assert.equal((await run('prepare')).tracks,2);
  assert.equal((await start('local','blocked.flac',21)).data.error,'LIBRARY_RELOCATING');
  assert.equal((await submit('preview',{folder:'a'.repeat(64)})).status,403);
  await fs.copyFile(join(music,'uno.flac'),join(target,'dos.flac'));
  await fs.copyFile(join(music,'viaje.m3u'),join(target,'viaje.m3u'));
  const incomplete=(await run('preview',{folder})).preview;
  assert.equal(incomplete.missing,1);assert.equal(incomplete.complete,false);
  await service.stop();await service.start();
  assert.equal((await current()).scan.relocation.frozen,true);
  await fs.copyFile(join(music,'dos.flac'),join(target,'uno.flac'));
  const lists=(await run('preview',{folder})).preview;
  assert.equal(lists.playlistsChanged,true);
  await fs.writeFile(join(target,'viaje.m3u'),'dos.flac\nuno.flac\ndos.flac\n');
  const firstTry=(await run('preview',{folder})).preview;
  assert.equal(firstTry.renamed,2);
  assert.equal(firstTry.complete,true);
  assert.equal((await submit('apply',{folder,confirmation:'x'})).status,409);
  await fs.appendFile(join(target,'uno.flac'),'changed');
  assert.equal((await run('apply',{folder,confirmation:firstTry.confirmation})).error,'RELOCATION_CHANGED');
  assert.equal((await current()).musicDir,music);
  assert.deepEqual((await api('/catalog/tracks')).data.items,songs);
  await fs.copyFile(join(music,'dos.flac'),join(target,'uno.flac'));
  const next=(await run('preview',{folder})).preview;
  assert.equal((await run('apply',{folder,confirmation:next.confirmation})).applied,true);
  assert.equal((await current()).musicDir,target);
  assert.equal((await submit('apply',{folder,confirmation:next.confirmation})).status,409);
  assert.deepEqual((await api('/catalog/tracks')).data.items,songs);
  await service.stop();await service.start();
  assert.equal((await current()).musicDir,target);
  assert.equal((await current()).scan.lastScan.probed,0);
  assert.deepEqual((await api('/catalog/playlists')).data.items[0],fileList);
  assert.deepEqual((await api('/library/playlists/'+stored.id)).data.playlist.tracks.map(v=>v.track.id),songs.map(v=>v.id));
  assert.equal((await api('/library')).data.favorites[0].track.id,first.id);
  const audio=await fetch(service.base+'/audio/'+encodeURIComponent(first.id)+'?download=1',{headers:{authorization:'Bearer '+admin}});
  assert.equal(audio.status,200);
  assert.ok(Buffer.from(await audio.arrayBuffer()).equals(await fs.readFile(join(music,'uno.flac'))));
  assert.equal((await op('folders')).data.items.some(e=>e.key===folder),false);
  await run('prepare');
  assert.equal(await run('cancel'),null);
});

test('same mount and renamed twins never inherit each other’s public IDs',options,async t=>{
  const {music,op,list,service,admin}=await setup(t);
  const get=path=>service.call(path,{token:admin});
  const run=async(action,more={})=>{
    const q={revision:(await list()).revision,action,source:'local',...more};
    const reply=action==='scan'?await op('scan',{}):await op('relocation',q,'POST');
    assert.equal(reply.status,action==='scan'?202:200,reply.data.error);
    for(let i=0;i<300;i++){
      const s=(await list()).items.find(s=>s.id==='local');
      if(!s.scan.scanning)return s.scan.relocation;
      await delay(15);
    }
    throw Error('timeout');
  };
  await song(join(music,'uno.flac'),'Gemelas');
  await fs.copyFile(join(music,'uno.flac'),join(music,'dos.flac'));
  await run('scan');
  const ids=(await get('/catalog/tracks')).data.items.map(v=>v.id);
  await run('prepare');
  await fs.rename(music,music+'.original');
  await fs.mkdir(music);
  await fs.copyFile(join(music+'.original','uno.flac'),join(music,'tres.flac'));
  await fs.copyFile(join(music+'.original','dos.flac'),join(music,'cuatro.flac'));
  const q=(await run('preview')).preview;
  assert.equal(q.ambiguous,2);assert.equal(q.confirmation,undefined);
  await run('scan');
  assert.deepEqual((await get('/catalog/tracks')).data.items.map(v=>v.id),ids);
  await fs.rename(join(music,'tres.flac'),join(music,'uno.flac'));
  const exact=(await run('preview')).preview;
  assert.equal(exact.renamed,1);
  assert.equal((await run('apply',{confirmation:exact.confirmation})).matched,2);
  assert.deepEqual((await get('/catalog/tracks')).data.items.map(v=>v.id),ids);
});

test('a relocated managed source can start without the previous volume, retaining its original permissions',options,async t=>{
  const {service,create,op,list,base,dir}=await setup(t);
  const added=await create('Estudio');
  const library=added.data.items.find(i=>i.name==='Estudio');
  const view=async()=>(await list()).items.find(s=>s.id===library.id);
  const wait=async()=>{
    for(let i=0;i<200;i++){
      const src=await view();
      if(!src.scan.scanning)return src;
      await delay(25);
    }
    throw Error('timeout');
  };
  await wait();
  const copy=join(base,'SSD');
  await fs.mkdir(copy);
  await song(join(library.musicDir,'a.flac'),'Mudanza');
  await fs.copyFile(join(library.musicDir,'a.flac'),join(copy,'a.flac'));
  await op('scan?source='+library.id,{});
  assert.equal((await wait()).scan.lastScan.tracks,1);
  const run=async(action,opts={})=>{
    const r=await op('relocation',{revision:(await list()).revision,action,source:library.id,...opts},'POST');
    assert.equal(r.status,200,r.data.error);
    return (await wait()).scan.relocation;
  };
  await run('prepare');
  const folder=(await op('folders')).data.items.find(o=>o.name==='SSD').key;
  const confirmation=(await run('preview',{folder})).preview.confirmation;
  assert.equal((await run('apply',{confirmation,folder})).applied,true);
  await service.stop();
  await fs.rename(library.musicDir,join(dir,'detached'));
  await service.start();
  const active=await view();
  assert.ok(active.enabled && !active.blocked && active.canUpload);
  assert.equal(active.musicDir,copy);
  assert.equal(active.scan.lastScan.tracks,1);
});
