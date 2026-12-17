'use strict';
const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const http=require('node:http');
const {join}=require('node:path');
const os=require('node:os');
const {once}=require('node:events');
const {randomBytes}=require('node:crypto');
const {processFixture,song}=require('./native-fixture');
const options={skip:!process.env.RUST_CORE_BIN,timeout:60000};

test('music references use own libraries, exact ISRC, disambiguation, credits and explicit module consent',options,async t=>{
  const dir=await fs.mkdtemp(join(os.tmpdir(),'dm-matching-'));
  const password=randomBytes(20).toString('hex'), key=randomBytes(30).toString('hex');
  let searches=0;
  const provider=http.createServer((req,res)=>{
    assert.equal(req.headers.authorization,'Bearer '+key);
    res.writeHead(200,{'content-type':'application/json'});
    if(req.url==='/module/v1/')return res.end(JSON.stringify({name:'Demo',apiVersion:1,
      capabilities:{audio:true,search:true,artwork:false,lyrics:false,browse:true}}));
    searches++;
    assert.match(req.url,/^\/module\/v1\/catalog\/search\?q=/);
    res.end(JSON.stringify({tracks:[{id:'one',title:'Estrellas',artist:'Sol',album:'Noche',duration:186,externalIds:{deezer:'51',unsafe:'private'},streamUrl:'private'}]}));
  });
  provider.listen(0,'127.0.0.1');
  await once(provider,'listening');
  const origin='http://127.0.0.1:'+provider.address().port;
  const config=join(dir,'settings.json');
  await fs.writeFile(join(dir,'key'),key);
  await fs.writeFile(config,JSON.stringify({version:1,external:{enabled:true},sources:[
    {id:'sample',name:'Demo',origin,type:'http',tokenFile:'key'}]}));
  const service=await processFixture(t,dir,{SOURCES_FILE:config});
  t.after(async()=>{
    await service.stop();
    provider.closeAllConnections();
    await new Promise(done=>provider.close(done));
    await fs.rm(dir,{recursive:true,force:true});
  });
  const mbid='b8f288a4-87b4-4c62-9b86-a6cdc6086762';
  await song(join(dir,'music','Test.flac'),'Días de sol',['-metadata','ISRC=ESABC2500012','-metadata','COMPOSER=Sol Alba',
    '-metadata','PRODUCER=Mar','-metadata','LYRICIST=Sol','-metadata','MUSICBRAINZ_ARTISTID='+mbid]);
  await song(join(dir,'music','Live.flac'),'Días de sol (Live)');
  service.cli(['user','add','alex','--admin','--password-stdin'],password+'\n');
  await service.start();
  const token=(await service.login('alex',password)).data.session.token;
  const resolve=(tracks,extra={})=>service.call('/catalog/resolve',{token,body:{tracks,...extra}});
  const ref={title:'Dias de SOL',artist:'sol',album:'Viaje',duration:1};
  const missing={title:'Estrellas',artist:'Sol',duration:185,album:'Noche',id:'secret:one',path:'/private'};
  const byCode={title:'Other name',isrc:'ES-ABC-25-00012',artist:'Sol'};
  assert.equal((await service.call('/catalog/resolve',{body:{tracks:[ref]}})).status,401);
  assert.equal((await resolve([{title:'/private/audio.flac'}])).status,400);
  const local=await resolve([ref,missing,byCode,ref,{...ref,duration:23}]);
  assert.equal(local.status,200);
  assert.deepEqual(local.data.matches.map(m=>m.state),['likely','missing','exact','likely','review']);
  const [first,live]=local.data.matches[0].choices;
  assert.equal(first.track.composer,'Sol Alba');
  assert.equal(first.track.producer,'Mar');
  assert.equal(first.track.lyricist,'Sol');
  assert.equal(first.track.artistMbid,mbid);
  assert.equal(live.reason,'version');
  assert.equal(local.data.matches[2].choices[0].track.id,first.track.id);
  assert.equal(searches,0);
  const remote=await resolve([ref,missing],{modules:true});
  assert.equal(remote.data.matches[1].choices[0].track.id,'sample:one');
  assert.equal(searches,1);
  assert.ok(!JSON.stringify(remote.data).includes('private'));
  assert.equal((await resolve([ref],{source:'unknown'})).status,404);
  assert.equal((await resolve(new Array(17).fill(missing),{modules:true})).status,413);
});
