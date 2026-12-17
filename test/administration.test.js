'use strict';
const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const {join}=require('node:path');
const os=require('node:os');
const {once}=require('node:events');
const {randomBytes}=require('node:crypto');
const {processFixture,delay,song}=require('./native-fixture');
const {createExampleModule}=require('../examples/module/server');
const options={skip:!process.env.RUST_CORE_BIN};
const secret=()=>randomBytes(20).toString('hex');

async function environment(t,stream,extra={}) {
  const temp=await fs.mkdtemp(join(os.tmpdir(),'dm-admin-'));
  const root=join(temp,'home'),files=join(root,'music');
  const second=join(temp,'records'),token=secret();
  const file=join(temp,'settings.json');
  const module=await createExampleModule({token,dataDir:join(temp,'module')});
  if(stream){
    const [handle]=module.listeners('request');
    module.off('request',handle);
    module.on('request',(req,res)=>req.url.startsWith('/module/v1/audio/')?stream(res):handle(req,res));
  }
  module.listen(0,'127.0.0.1');
  await once(module,'listening');
  const origin='http://127.0.0.1:'+module.address().port;
  await song(join(files,'first.flac'),'Primera');
  await song(join(second,'second.flac'),'Segunda');
  const config={version:1,external:{enabled:true},sources:[
    {type:'local',id:'records',name:'Vinilos',musicDir:second,enabled:false},
    {type:'http',id:'mounted',name:'Compartido',tokenFile:'secret',origin,enabled:false}
  ]};
  await fs.writeFile(file,JSON.stringify(config));
  const directory=join(temp,'more');
  await fs.mkdir(directory);
  const service=await processFixture(t,root,{SOURCES_FILE:file,ADDON_ORIGINS:origin,LIBRARY_BASE_DIR:directory,DUOMUSIC_PLUGIN_CATALOGS:join(temp,'plugins.json'),...extra});
  t.after(async()=>{
    await service.stop();
    module.closeAllConnections();
    await new Promise(resolve=>module.close(resolve));
    await fs.rm(temp,{recursive:true,force:true});
  });
  const pass=secret();
  for(const name of ['admin','listener']){
    service.cli(['user','add',name,...(name==='admin'?['--admin']:[]),'--password-stdin'],pass+'\n');
  }
  await service.start();
  const admin=(await service.login('admin',pass)).data.session.token;
  const listener=(await service.login('listener',pass)).data.session.token;
  const call=(route,body,method,credential=admin)=>service.call('/admin/'+route,{body,method,token:credential});
  const get=route=>service.call(route,{token:listener});
  return {temp,file,config,service,origin,token,call,get,listener,root,second,module};
}

test('failed and recovered HTTP providers invalidate available controls independently of admin writes',options,async t=>{
  const {call,get,origin,token,module}=await environment(t);
  const before=(await call('sources')).data;
  const saved=await call('sources',{revision:before.revision,id:'live',origin,token});
  const initial=(await get('/sources')).data;
  assert.equal(initial.items.live.available,true);
  const [handler]=module.listeners('request');
  let probes=0,outage=true;
  module.off('request',handler);
  module.on('request',(req,res)=>{
    if(req.url==='/module/v1/'&&outage){
      probes++;
      setTimeout(()=>res.writeHead(503).end(),150);
      return;
    }
    return handler(req,res);
  });
  const replies=await Promise.all(Array.from({length:5},()=>get('/sources')));
  const down=replies[0].data;
  assert.equal(down.items.live.available,false);
  assert.notEqual(down.revision,initial.revision);
  assert.ok(probes<=2,'simultaneous failures share an upstream probe');
  assert.equal((await get('/sources?revision='+down.revision)).status,304);
  assert.equal((await get('/catalog/tracks?source=local')).status,200);
  outage=false;
  const probe=await call('sources/probe',{id:'live'});
  assert.equal(probe.data.available,true);
  const recovered=await get('/sources?revision='+down.revision);
  assert.equal(recovered.status,200);
  assert.equal(recovered.data.items.live.available,true);
  assert.equal((await call('sources')).data.revision,saved.data.revision);
});

test('active streams survive a label change but cannot continue after a source is removed',options,async t=>{
  let upstream;
  const {service,call,listener,origin,token}=await environment(t,res=>{
    upstream=res;
    res.writeHead(200,{'content-type':'audio/mpeg','content-length':'12'});
    res.write('aaaa');
  });
  const first=(await call('sources')).data;
  const add=await call('sources',{revision:first.revision,id:'live',origin,token,name:'Prueba'});
  assert.equal(add.status,200);
  const res=await fetch(service.base+'/audio/live:track-1',{headers:{authorization:'Bearer '+listener},
    signal:AbortSignal.timeout(15000)});
  assert.equal(res.status,200);
  const body=res.body.getReader();
  assert.equal(Buffer.from((await body.read()).value).toString(),'aaaa');
  const renamed=await call('sources/live',{revision:add.data.revision,name:'Sala'},'PATCH');
  assert.equal(renamed.status,200);
  upstream.write('bbbb');
  assert.equal(Buffer.from((await body.read()).value).toString(),'bbbb');
  const remove=await call('sources/live',{revision:renamed.data.revision},'DELETE');
  assert.equal(remove.status,200);
  upstream.end('cccc');
  await assert.rejects(body.read(),err=>err.name!=='TimeoutError');
});

test('only a local admin can set a persistent display name without changing the instance ID',options,async t=>{
  const {service,call,listener}=await environment(t);
  const {serverId,serverName}= (await service.call('')).data;
  const change=(name,current=serverName,token)=>call('server',{name,current},'PATCH',token);
  assert.equal((await change('Otro',serverName,listener)).status,403);
  for(const name of ['  ','Línea\npartida','z'.repeat(81),123]){
    assert.equal((await change(name)).status,400);
  }
  const value='Estudio de María';
  assert.equal((await change(' '+value+' ')).data.serverName,value);
  assert.equal((await change('Edición antigua')).status,409);
  await service.stop();await service.start();
  const discovery=(await service.call('')).data;
  assert.equal(discovery.serverId,serverId);
  assert.equal(discovery.serverName,value);
  assert.equal((await call('overview')).data.nameOverridden,true);
  assert.equal((await change(null,value)).data.serverName,serverName);
  assert.equal((await call('overview')).data.events[0].action,'rename');
});

test('live add-ons only use approved hosts, survive restarts, reject stale writes and never disclose credentials',options,async t=>{
  const {temp,file,service,origin,token,call,get,listener}=await environment(t);
  const initial=await fs.readFile(file,'utf8');
  assert.equal((await get('/admin/overview')).status,403);
  assert.equal((await get('/admin/sources')).status,403);
  assert.equal((await call('sources/probe',{origin,token},'POST',listener)).status,403);
  const over=(await call('overview')).data;
  assert.equal(over.localUsers,2);
  assert.equal(over.sessions,2);
  const inventory=async()=> (await call('sources')).data;
  const first=await inventory();
  assert.equal(first.items.length,3);
  assert.equal(first.items.filter(i=>i.enabled).length,1);
  assert.deepEqual(first.approvedOrigins,[origin]);
  assert.equal((await call('sources/probe',{id:'mounted'})).data.error,'MODULE_SECRET_UNAVAILABLE');
  assert.equal((await call('sources/probe',{origin:'http://127.0.0.1:9',token})).status,403);
  assert.notEqual((await call('sources/probe',{origin,token:'bad'})).status,200);
  const ok=await call('sources/probe',{origin,token});
  assert.equal(ok.data.capabilities.audio,true);
  const incoming={id:'extra',origin,token,revision:first.revision,name:'Desde el panel',default:true,timeoutMs:1450};
  assert.equal((await call('sources',{...incoming,id:'local'})).status,400);
  assert.equal((await call('sources',{...incoming,token:secret()})).status,503);
  assert.equal((await inventory()).revision,first.revision);
  const saved=await call('sources',incoming);
  assert.equal(saved.status,200,JSON.stringify(saved.data));
  const extra=saved.data.items.find(i=>i.id==='extra');
  assert.equal(extra.name,'Desde el panel');
  assert.equal(extra.managed,true);
  assert.equal(extra.timeoutMs,1450);
  assert.equal(saved.data.defaultSource,'extra');
  const edit=(body,method='PATCH')=>call('sources/extra',body,method);
  assert.equal((await edit({revision:first.revision,enabled:false})).status,409);
  assert.equal((await edit({revision:saved.data.revision,origin:'http://example.test'})).status,403);
  assert.equal((await edit({revision:saved.data.revision,token:secret()})).status,503);
  assert.equal((await get('/catalog/tracks')).data.items[0].id,'extra:track-1');
  assert.equal((await get('/audio/extra:track-1')).status,200);
  const current=(await get('/sources')).data.revision;
  assert.equal((await get('/sources?revision='+current)).status,304);
  const stopped=await edit({revision:saved.data.revision,enabled:false});
  assert.equal((await get('/sources?revision='+current)).status,200);
  assert.equal(stopped.data.defaultSource,'local');
  assert.equal((await get('/catalog/tracks?source=extra')).status,404);
  assert.equal((await get('/audio/extra:track-1')).status,404);
  await service.stop();await service.start();
  const stored=await inventory();
  assert.equal(stored.items.find(i=>i.id==='extra').enabled,false);
  const restored=await edit({revision:stored.revision,enabled:true,name:'Nueva etiqueta'});
  assert.equal(restored.status,200);
  assert.equal((await get('/sources')).data.items.extra.name,'Nueva etiqueta');
  await fs.writeFile(join(temp,'secret'),token);
  const enabled=await call('sources/mounted',{enabled:true,revision:restored.data.revision},'PATCH');
  assert.equal(enabled.status,200);
  const rev=enabled.data.revision;
  assert.equal((await call('sources/mounted',{revision:rev},'DELETE')).status,403);
  for(const detail of [ok.data,stored,enabled.data,(await call('overview')).data,(await get('/sources')).data]){
    const raw=JSON.stringify(detail);
    assert.ok(!raw.includes(token) && !raw.includes('tokenFile'));
  }
  assert.equal((await edit({revision:rev},'DELETE')).status,200);
  assert.equal((await get('/audio/extra:track-1')).status,404);
  assert.equal(await fs.readFile(file,'utf8'),initial);
});

test('scans, configuration reload and cache clearing are isolated from the original files',options,async t=>{
  const {file,config,call,get,root,second,service}=await environment(t);
  const rev=async()=> (await call('sources')).data.revision;
  const now=await rev();
  const saved=await call('sources/records',{enabled:true,default:true,revision:now},'PATCH');
  assert.equal(saved.status,200);
  async function wait(){
    for(let i=0;i<200;i++){
      const scan=(await call('scan?source=records')).data;
      assert.deepEqual(Object.keys(scan.libraries),['records']);
      if(!scan.scanning)return scan.lastScan;
      await delay(15);
    }
    throw Error('Timed out scanning records');
  }
  assert.equal((await wait()).tracks,1);
  assert.equal((await get('/catalog/tracks')).data.items[0].title,'Segunda');
  assert.equal((await call('scan?allowEmpty=true',{})).status,400);
  assert.equal((await call('scan?source=missing',{})).status,404);
  await song(join(second,'third.flac'),'Tercera');
  assert.equal((await call('scan?source=records',{})).status,202);
  assert.equal((await wait()).tracks,2);
  await fs.writeFile(file,'{');
  assert.equal((await call('sources/reload',{revision:await rev()})).status,409);
  assert.equal((await get('/catalog/tracks')).data.total,2);
  await fs.writeFile(file,JSON.stringify({...config,sources:[...config.sources,{id:'discs',type:'local',enabled:false}]}));
  const reload=await call('sources/reload',{revision:await rev()});
  assert.equal(reload.status,200);
  assert.equal(reload.data.items.length,4);
  const marker=join(root,'cache','keep.txt');
  await fs.writeFile(marker,'untouched');
  const track=(await get('/catalog/tracks')).data.items[0];
  assert.equal((await get('/audio/'+track.id+'?quality=192')).status,200);
  const overview=(await call('overview')).data;
  assert.ok(overview.cache.files>=1);
  assert.equal((await call('cache',{confirm:'no'},'DELETE')).status,400);
  const cleaned=await call('cache',{confirm:overview.serverId},'DELETE');
  assert.equal(cleaned.status,200);
  assert.ok(cleaned.data.removed>=1);
  assert.equal(cleaned.data.cache.files,0);
  assert.equal(await fs.readFile(marker,'utf8'),'untouched');
  assert.equal((await get('/audio/'+track.id)).status,200);
  assert.equal((await service.call('/admin/sources')).status,401);
});

test('approved library picker never accepts arbitrary paths, links or overlapping folders',options,async t=>{
  const {temp,call,get,service,listener}=await environment(t);
  const parent=join(temp,'more'),dir=join(parent,'Sesiones'),file=join(dir,'bonus.flac');
  await song(file,'Canción extra');
  await fs.mkdir(join(parent,'.private'));
  await fs.symlink(join(temp,'records'),join(parent,'linked'));
  const inventory=async()=> (await call('sources')).data;
  const first=await inventory();
  assert.equal(first.canAddFolders,true);
  assert.equal((await call('folders',undefined,'GET',listener)).status,403);
  const folders=(await call('folders')).data.items;
  assert.deepEqual(folders.map(f=>f.name),['Sesiones']);
  const add={type:'local',revision:first.revision,id:'bonus',folder:folders[0].key,name:'Mi colección'};
  assert.equal((await call('sources',{...add,folder:dir})).status,409);
  assert.equal((await call('sources',{...add,musicDir:dir})).status,403);
  assert.equal((await call('sources',add)).status,200);
  for(let n=0;n<100;n++){
    if(!(await call('scan?source=bonus')).data.scanning)break;
    await delay(20);
  }
  assert.equal((await get('/catalog/tracks?source=bonus')).data.items[0].title,'Canción extra');
  assert.equal((await call('folders')).data.items.length,0);
  assert.equal((await call('sources',{...add,id:'dupe',revision:(await inventory()).revision})).status,409);
  await service.stop();await service.start();
  const after=await inventory();
  assert.equal(after.items.find(s=>s.id==='bonus').name,'Mi colección');
  assert.equal((await call('sources/bonus',{revision:after.revision},'DELETE')).status,200);
  assert.equal((await get('/catalog/tracks?source=bonus')).status,404);
  assert.ok((await fs.stat(file)).size>0);
  assert.equal((await call('folders')).data.items[0].name,'Sesiones');
  const removed=(await inventory()).revision;
  await fs.rename(dir,join(temp,'moved'));
  await fs.symlink(join(temp,'records'),dir);
  assert.equal((await call('sources',{...add,revision:removed})).status,409);
});

test('rejecting a rotated file token leaves the previous module working until an explicit, valid reload',options,async t=>{
  const {temp,call,get,token}=await environment(t);
  const key=join(temp,'secret');
  await fs.writeFile(key,token);
  const current=await call('sources');
  const active=await call('sources/mounted',{enabled:true,revision:current.data.revision},'PATCH');
  assert.equal(active.status,200);
  await fs.writeFile(key,secret());
  const rename=await call('sources/local',{name:'Principal',revision:active.data.revision},'PATCH');
  assert.equal(rename.status,200);
  const rejected=await call('sources/reload',{revision:rename.data.revision});
  assert.equal(rejected.status,503);
  assert.equal(rejected.data.error,'SOURCE_CREDENTIALS_REJECTED');
  assert.equal((await get('/catalog/tracks?source=mounted')).status,200);
  await fs.writeFile(key,token);
  assert.equal((await call('sources/reload',{revision:rename.data.revision})).status,200);
});

test('Plugin catalog admits only approved origins, pins the descriptor and updates without a secret in responses',options,async t=>{
  const {temp,origin,token,call,listener}=await environment(t);
  const pkg=JSON.parse(await fs.readFile(join(__dirname,'../examples/module/repository.json'),'utf8'));
  const entry=pkg.plugins[0];
  entry.origin=origin;
  pkg.plugins.push({...entry,id:'outside',origin:'https://other.invalid'});
  const write=()=>fs.writeFile(join(temp,'plugins.json'),JSON.stringify(pkg));
  await write();
  const catalog=async()=> (await call('plugins')).data;
  assert.equal((await call('plugins',undefined,'GET',listener)).status,403);
  const list=await catalog();
  assert.equal(list.items.length,1);
  const install=async(p,key)=>call('plugins',{revision:(await call('sources')).data.revision,package:p.revision,token:key});
  const result=await install(list.items[0],token);
  assert.equal(result.status,200);
  assert(!JSON.stringify(result.data).includes(token));
  assert.equal(result.data.items.find(m=>m.id==='demo').package.version,'1.0.0');
  entry.version='1.1.0';
  await write();
  assert.equal((await install(list.items[0])).status,400);
  const update=await install((await catalog()).items[0]);
  assert.equal(update.status,200);
  assert.equal(update.data.items.find(m=>m.id==='demo').package.version,'1.1.0');
  entry.capabilities.download=false;await write();
  assert.equal((await install((await catalog()).items[0])).status,409);
  await fs.writeFile(join(temp,'plugins.json'),JSON.stringify({payload:'e30',signature:'bad'}));
  assert.equal((await catalog()).invalidRepositories,1);
});

test('Owner can correct catalog metadata, inspect duplicates, edit a cover and restore the original',options,async t=>{
  const {call,get,service,listener}=await environment(t);
  const local=(action='browse',fields={})=>call('metadata',{source:'local',action,...fields});
  assert.equal((await call('metadata',{action:'browse',source:'local'},'POST',listener)).status,403);
  const {data:initial}=await local();
  const first=initial.items[0];
  assert.equal(first.title,'Primera');
  const input=join(service.env.MUSIC_DIR,'first.flac');
  const bytes=await fs.readFile(input);
  await fs.copyFile(input,join(service.env.MUSIC_DIR,'other.flac'));
  const admin=(await local('save',{id:first.id,title:'Primera',artist:'Sol',album:'Viaje',year:1994,
    image:Buffer.from([137,80,78,71,13,10,26,10,0]).toString('base64')}));
  assert.equal(admin.status,200);
  const ready=async()=>{
    for(let i=0;i<60;i++){
      await new Promise(resolve=>setTimeout(resolve,110));
      if(!(await call('overview')).data.scan.scanning)return;
    }
    assert.fail('scan timeout');
  };
  await ready();
  const {data:dupes}=await local('duplicates');
  assert.equal(dupes.items.length,2);
  const edited=dupes.items.find(x=>x.id===first.id);
  assert(edited.customArtwork);
  assert.equal(edited.year,1994);
  const artwork=await get('/catalog/artwork/'+encodeURIComponent(first.id));
  assert.equal(artwork.status,200);
  assert.equal(artwork.headers.get('content-type'),'image/png');
  assert.equal((await local('reset',{id:first.id,updated:'old'})).status,409);
  assert.equal((await local('save',{id:first.id,updated:edited.updated,title:'Corrección',artist:'Nube',album:'Tarde',explicit:true})).status,200);
  await ready();
  const corrected=(await local('browse',{query:'correccion'})).data.items[0];
  assert.equal(corrected.artist,'Nube');
  assert.equal(corrected.id,first.id);
  assert(corrected.explicit);
  assert.equal((await local('reset',{id:first.id,updated:corrected.updated})).status,200);
  await ready();
  const restored=(await get('/catalog/tracks/'+first.id)).data;
  assert.equal(restored.title||restored.track?.title,'Primera');
  assert.deepEqual(await fs.readFile(input),bytes);
});

test('snapshots are opt-in, verified, server-local and independent of existing operator copies',options,async t=>{
  const {call,listener,root,service}=await environment(t);
  const check=async()=>{
    for(let i=0;i<100;i++){
      const r=await call('maintenance');
      assert.equal(r.status,200);
      if(!r.data.busy)return r.data;
      await delay(50);
    }
    assert.fail('Timed out waiting for snapshot');
  };
  assert.equal((await call('maintenance',undefined,'GET',listener)).status,403);
  assert.equal((await call('maintenance',{action:'backup'},'POST',listener)).status,403);
  const initial=await check();
  assert.equal(initial.daily,false);
  assert.deepEqual(initial.items,[]);
  const manual=join(root,'operator-snapshot');
  service.cli(['backup','create',manual]);
  assert.equal((await call('maintenance',{action:'schedule',daily:true})).status,200);
  const daily=await check();
  assert.equal(daily.daily,true);
  assert.equal(daily.failure,null);
  assert.equal(daily.items.length,1);
  const item=daily.items[0];
  const snapshot=join(root,'managed-backups',item.id);
  assert.ok(item.bytes>100);
  assert.ok(item.verified>=item.created);
  service.cli(['backup','verify',snapshot]);
  assert.equal((await call('maintenance',{action:'backup'})).status,429);
  assert.equal((await call('maintenance',{action:'verify',id:manual})).status,404);
  assert.equal((await call('maintenance',{action:'verify',id:item.id})).status,200);
  assert.equal((await check()).failure,null);
  await fs.appendFile(join(snapshot,'core.sqlite'),'corrupted');
  await call('maintenance',{action:'verify',id:item.id});
  const failed=await check();
  assert.equal(failed.failure,'backup-invalid');
  assert.equal(failed.items[0].verified,0);
  assert.equal((await call('maintenance',{action:'schedule',daily:false})).data.daily,false);
  service.cli(['backup','verify',manual]);
  await service.stop();
  await service.start();
  assert.equal((await fs.readdir(join(root,'managed-backups'))).length,1);
});


test('Smart playlists evaluate fresh favorites, isolate accounts and reject concurrent edits',options,async t=>{
  const {service,listener,get}=await environment(t);
  const {items}= (await get('/catalog/tracks')).data
  const path='/library/smart';
  const user=await service.call('/auth/me',{token:listener})
  assert.equal(user.status,200)
  const call=(key,body,method,token=listener)=>service.call(path+key,{body,method,token})
  const rule={minPlays:0,days:30,minSeconds:0,maxSeconds:0,order:'recent',artist:'Sol',favorites:true,limit:10}
  assert.equal((await call('',{rule:{...rule,order:'unknown'},name:'Music'})).status,400)
  const added=await call('',{rule,name:'Music'})
  assert.equal(added.status,200)
  assert.deepEqual(added.data.tracks,[])
  const key='/'+added.data.id
  const item=items[0]
  assert.equal((await service.call('/library/favorites/'+item.id,{token:listener,method:'PUT',body:{track:item}})).status,200)
  assert.equal((await call(key)).data.tracks[0].id,item.id)
  const edited=await call(key,{name:'Edited',rule:{...rule,minSeconds:360},revision:1},'PATCH')
  assert.equal(edited.status,200)
  assert.deepEqual(edited.data.tracks,[])
  assert.equal((await call(key,{name:'Later',rule,revision:1},'PATCH')).status,409)
  const pass=secret()
  service.cli(['user','add','secondlistener','--password-stdin'],pass+'\n')
  const other=(await service.login('secondlistener',pass)).data.session.token
  assert.deepEqual((await call('',undefined,'GET',other)).data.items,[])
  assert.equal((await call(key,undefined,'GET',other)).status,404)
  assert.equal((await call(key,{revision:2},'DELETE',other)).status,404)
  assert.equal((await call(key,{revision:2},'DELETE')).status,200)
});


test('trusted connector repository and material permission changes require fresh approval',options,async t=>{
  const {generateKeyPairSync,sign}=require('node:crypto')
  const {publicKey,privateKey}=generateKeyPairSync('ed25519')
  const {temp,call,get,module,origin,token}=await environment(t,null,{DUOMUSIC_PLUGIN_KEYS:publicKey.export({format:'jwk'}).x})
  const repo=JSON.parse(await fs.readFile(join(__dirname,'../examples/module/repository.json'),'utf8'))
  const pkg=repo.plugins[0]
  pkg.origin=origin
  const path=join(temp,'plugins.json')
  const save=async()=>{
    const bytes=Buffer.from(JSON.stringify(repo))
    await fs.writeFile(path,JSON.stringify({payload:bytes.toString('base64url'),signature:sign(null,bytes,privateKey).toString('base64url')}))
  }
  await fs.writeFile(path,JSON.stringify(repo))
  assert.equal((await call('plugins')).data.invalidRepositories,1)
  await save()
  const install=async key=>{
    const row=(await call('plugins')).data.items[0]
    assert.equal(row.signed,true)
    return call('plugins',{revision:(await call('sources')).data.revision,package:row.revision,token:key})
  }
  const action=await install(token)
  assert.equal(action.status,200)
  const [handler]=module.listeners('request')
  module.off('request',handler)
  module.on('request',(req,res)=>{
    if(!/^\/module\/v1\/?$/.test(req.url))return handler(req,res)
    res.writeHead(200,{'content-type':'application/json'})
    res.end(JSON.stringify({name:'Demo',apiVersion:1,capabilities:{...pkg.capabilities,download:false}}))
  })
  const check=await call('sources/probe',{id:'demo'})
  assert.equal(check.status,409)
  assert.equal(check.data.error,'PLUGIN_CAPABILITIES_CHANGED')
  const observed=(await call('operations')).data.modules.find(m=>m.id==='demo')
  assert.equal(observed.issue,'PLUGIN_CAPABILITIES_CHANGED')
  assert.equal(observed.available,false)
  assert(!JSON.stringify(observed).includes(token))
  assert.equal((await get('/sources')).data.items.demo.available,false)
  assert.equal((await install()).status,409)
  pkg.capabilities.download=false
  pkg.version='1.0.1'
  await save()
  assert.equal((await install()).status,200)
  const active=(await get('/sources')).data.items.demo
  assert.equal(active.available,true)
  assert.equal(active.capabilities.download,false)
});
