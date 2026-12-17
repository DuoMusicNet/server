'use strict';
const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const {join}=require('node:path');
const os=require('node:os');
const {randomBytes}=require('node:crypto');
const {processFixture,song}=require('./native-fixture');
const options={skip:!process.env.RUST_CORE_BIN,timeout:60000};

async function ready(t) {
  const root=await fs.mkdtemp(join(os.tmpdir(),'dm-groups-'));
  const server=await processFixture(t,root);
  t.after(async()=>{await server.stop();await fs.rm(root,{recursive:true,force:true})});
  const pass=randomBytes(20).toString('hex');
  server.cli(['user','add','maite','--admin','--password-stdin'],pass+'\n');
  server.cli(['user','add','miren','--password-stdin'],pass+'\n');
  const ids=['a','b','c'];
  for(const [index,letter] of ids.entries())await song(join(root,'music',letter+'.flac'),'Fiesta '+letter,
     ['-metadata','genre='+(index===0?'Soul':'Rock'),'-metadata','date='+(index===2?'1988':'2008'),'-metadata','BPM='+(index===2?'80':'140')]);
  await server.start();
  const token=(await server.login('maite',pass)).data.session.token;
  const guest=(await server.login('miren',pass)).data.session.token;
  const send=(route,body,method,who=token)=>server.call(route,{token:who,body,method});
  const items=(await send('/catalog/tracks')).data.items;
  return {server,items,send,guest,token};
}
test('collection folders, pins, later and tags are separate per user. History restores full order after restart',options,async t=>{
  const {server,items:[a,b,c],send,guest}=await ready(t);
  const route='/library/organize';
  const organize=body=>send(route,body);
  const folder=(await organize({action:'folder',name:'Por escuchar'})).data.id;
  assert.ok(folder);
  assert.equal((await organize({action:'folder',name:'Por escuchar'})).status,409);
  const tag={action:'save',kind:'track',id:a.id,folder,pinned:true,later:true,tags:['rock','ROCK'],title:'forged'};
  assert.equal((await send(route,tag,'POST',guest)).status,404);
  assert.equal((await organize(tag)).status,200);
  assert.deepEqual((await send(route,undefined,'GET',guest)).data.items,[]);
  const list=(await send('/library/playlists',{name:'Antes',tracks:[b,a]})).data.playlist;
  const path='/library/playlists/'+list.id;
  assert.equal((await organize({action:'save',kind:'playlist',id:list.id,folder,pinned:true})).status,200);
  assert.equal((await send(path+'/tracks',{tracks:[c]})).status,200);
  assert.equal((await send(path,{name:'Después'},'PATCH')).status,200);
  const history=route+'?playlist='+list.id;
  assert.equal((await send(history,undefined,'GET',guest)).status,404);
  const {versions,current}=(await send(history)).data;
  assert.equal(versions.length,2);
  assert.equal(versions[1].count,2);
  assert.ok(versions[1].revision<current.revision);
  await server.stop();await server.start();
  const before=await organize();
  assert.equal(before.data.items.length,2);
  const saved=before.data.items.find(x=>x.kind==='track');
  assert.equal(saved.item.title,a.title);
  assert.deepEqual(saved.tags,['rock']);
  const undo={action:'restore',id:list.id,version:versions[1].revision,revision:current.revision};
  const restored=await organize(undo);
  assert.equal(restored.status,200,restored.data.error);
  assert.deepEqual(restored.data.playlist.tracks.map(row=>row.track.id),[b.id,a.id]);
  assert.equal(restored.data.playlist.name,'Antes');
  assert.equal((await organize(undo)).status,409);
  assert.equal((await organize({action:'removeFolder',id:folder})).status,200);
  assert.equal((await organize()).data.items[0].folder,null);
  assert.equal((await send(path,undefined,'DELETE')).status,200);
  assert.equal((await organize()).data.items.length,1);
  assert.equal((await organize()).data.trends,false);
  assert.equal((await organize({action:'preferences',trends:true,preferred:'a'.repeat(64)})).status,200);
  assert.equal((await organize()).data.trends,true);
  assert.equal((await organize()).data.preferred,'a'.repeat(64));
});

test('discovery only counts distinct opted-in listeners and respects facet filters',options,async t=>{
  const {server,items,send}=await ready(t);
  const api='/library/discovery';
  const base=(await send(api)).data;
  assert.equal(base.daily.length,3);
  assert.deepEqual((await send(api)).data.weekly,base.weekly);
  assert.equal(base.trends.length,0);
  assert.equal((await send(api+'?genre=Soul')).data.daily.length,1);
  assert.equal((await send(api+'?decade=1980')).data.weekly.length,1);
  assert.equal((await send(api+'?mood=Calma')).data.weekly.length,1);
  assert.equal((await send(api+'?artist=Otra')).data.daily.length,0);
  assert.equal((await send(api+'?decade=1985')).status,400);
  const {DatabaseSync}=require('node:sqlite');
  const db=new DatabaseSync(join(server.env.DATA_DIR,'core.sqlite'));
  const now=Date.now();
  try{
    db.exec('PRAGMA busy_timeout=1000');
    // Synthetic listeners only, in the disposable fixture database.
    for(let i=0;i<4;i++){
      db.prepare("INSERT INTO users VALUES(?,?,?,'user',0)").run('u'+i,'fake'+i,'unused');
      db.prepare("INSERT INTO collection_preferences(user_id,trends_since) VALUES(?,?)").run('u'+i,i<2?now-90000:null);
      for(let j=0;j<2;j++)db.prepare("INSERT INTO listening_log VALUES(?,?,NULL,'local',?,?,?,?,?,?,?,?)")
        .run('play'+i+j,'u'+i,items[0].id,'Sol','Viaje',JSON.stringify(items[0]),now-6000,now,5000,5);
    }
    assert.equal((await send(api)).data.trends.length,0);
    db.prepare("UPDATE collection_preferences SET trends_since=? WHERE user_id='u2'").run(now);
    assert.equal((await send(api)).data.trends.length,0);
    db.prepare("UPDATE collection_preferences SET trends_since=? WHERE user_id='u2'").run(now-90000);
    const trend=(await send(api)).data.trends[0];
    assert.equal(trend.listeners,3);
    assert.equal(trend.track.id,items[0].id);
    assert.deepEqual(Object.keys(trend).sort(),['listeners','track']);
    db.prepare("UPDATE collection_preferences SET trends_since=NULL WHERE user_id='u1'").run();
    assert.equal((await send(api)).data.trends.length,0);
  }finally{db.close()}
});
