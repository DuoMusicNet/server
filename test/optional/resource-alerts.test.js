'use strict';
// Deliberately opt-in. Exercises the real monitor interval on a temporary node.
const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const {join}=require('node:path');
const os=require('node:os');
const {randomBytes}=require('node:crypto');
const {processFixture,delay,song}=require('../native-fixture');

test('operations record, deduplicate and resolve a disconnected music volume without revealing its path',
  {skip:!process.env.RUST_CORE_BIN,timeout:160000},async t=>{
  const dir=await fs.realpath(await fs.mkdtemp(join(os.tmpdir(),'dm-alert-')));
  const music=join(dir,'private-mount');
  const absent=join(dir,'unmounted');
  const server=await processFixture(t,join(dir,'state'),{MUSIC_DIR:music});
  t.after(async()=>{await server.stop();await fs.rm(dir,{force:true,recursive:true})});
  await song(join(music,'song.flac'),'Antes del cambio');
  const pass=randomBytes(16).toString('hex');
  for(const name of ['admin','guest'])server.cli(['user','add',name,...(name==='admin'?['--admin']:[]),'--password-stdin'],pass+'\n');
  await server.start();
  try{
    await fs.rename(music,absent);
    const token=(await server.login('admin',pass)).data.session.token;
    const visitor=(await server.login('guest',pass)).data.session.token;
    const request=(path,body)=>server.call('/admin/'+path,{token,body});
    assert.equal((await server.call('/admin/operations',{token:visitor})).status,403);
    const events=async()=>{
      const reply=await request('operations');
      assert.equal(reply.status,200);
      const incidents=reply.data.incidents;
      assert.ok(Array.isArray(incidents));
      assert.ok(!JSON.stringify(incidents).includes(dir));
      return incidents.filter(i=>i.kind==='storage_unavailable'&&i.target==='local');
    };
    const until=async predicate=>{
      for(let i=0;i<75;i++){
        const items=await events();
        if(predicate(items))return items[0];
        await delay(1000);
      }
      throw Error('Timed out waiting for a real operations sample');
    };
    const outage=await until(items=>items.length===1 && items[0].resolved===null);
    assert.ok(outage.opened>0);
    for(let i=0;i<4;i++)assert.deepEqual(await events(),[outage]);
    await fs.rename(absent,music);
    assert.equal((await request('scan',{})).status,202);
    const event=await until(items=>items.length===1 && items[0].resolved>items[0].opened);
    assert.equal(event.id,outage.id);
    assert.equal((await server.call('/catalog/tracks',{token})).data.total,1);
  }finally{
    await server.stop();
  }
});
