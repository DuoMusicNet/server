'use strict';
const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const {join}=require('node:path');
const os=require('node:os');
const {once}=require('node:events');
const {randomBytes}=require('node:crypto');
const {processFixture,song}=require('./native-fixture');
const {createExampleModule}=require('../examples/module/server');

test('managed downloads honor formats, ranges, validators and module opt-in', {skip:!process.env.RUST_CORE_BIN},async t=>{
  const dir=await fs.mkdtemp(join(os.tmpdir(),'dm-export-'));
  const password=randomBytes(20).toString('hex'), key=randomBytes(30).toString('hex');
  const example=await createExampleModule({token:key,dataDir:join(dir,'module')});
  const [handler]=example.listeners('request');
  let exportsAllowed=true;
  example.off('request',handler);
  example.on('request',(req,res)=>{
    if(!exportsAllowed && req.url==='/module/v1/'){
      res.writeHead(200,{'content-type':'application/json'});
      return res.end(JSON.stringify({name:'Playback only',apiVersion:1,
        capabilities:{audio:true,search:true,artwork:true,lyrics:true,browse:true}}));
    }
    handler(req,res);
  });
  example.listen(0,'127.0.0.1');
  await once(example,'listening');
  t.after(async()=>{
    example.closeAllConnections();
    await new Promise(done=>example.close(done));
    await fs.rm(dir,{recursive:true,force:true});
  });
  const origin='http://127.0.0.1:'+example.address().port;
  const config=join(dir,'settings.json');
  await fs.writeFile(join(dir,'key'),key);
  await fs.writeFile(config,JSON.stringify({version:1,external:{enabled:true},
    sources:[{id:'sample',name:'Demo',origin,type:'http',tokenFile:'key'}]}));
  const service=await processFixture(t,dir,{SOURCES_FILE:config});
  const original=join(dir,'music','song.flac');
  await song(original,'Música del sur');
  service.cli(['user','add','alex','--admin','--password-stdin'],password+'\n');
  await service.start();
  const token=(await service.login('alex',password)).data.session.token;
  const call=(route,headers={},method='GET')=>service.call(route,{headers,method,token});
  assert.equal((await service.call('')).data.capabilities.downloads,true);
  const id=(await call('/catalog/tracks')).data.items[0].id;
  const audio='/audio/'+encodeURIComponent(id), file=audio+'?download=1';
  assert.equal((await service.call(file)).status,401);
  assert.equal((await call(audio)).headers.has('content-disposition'),false);
  assert.equal((await call(file+'&download=0')).status,400);
  const head=await call(file,{},'HEAD');
  const etag=head.headers.get('etag');
  assert.equal(head.status,200);
  assert.equal(head.data.length,0);
  assert.match(head.headers.get('content-disposition'),/attachment; .*filename\*=UTF-8''Sol%20-%20M%C3%BAsica%20del%20sur\.flac/);
  const start=await call(file,{Range:'bytes=0-2047'});
  const tail=await call(file,{Range:'bytes=2048-','If-Range':etag});
  assert.equal(start.status,206);
  assert.equal(tail.status,206);
  assert.deepEqual(Buffer.concat([start.data,tail.data]),await fs.readFile(original));
  assert.equal((await call(file,{Range:'bytes=2048-','If-Range':'"changed"'})).status,200);
  assert.equal((await call(file,{Range:'bytes=99999999-'})).status,416);
  const small=await call(file+'&quality=128&format=mp3');
  assert.equal(small.status,200);
  assert.match(small.headers.get('content-disposition'),/\.mp3$/);
  assert.equal(small.headers.get('content-type'),'audio/mpeg');
  const warm=audio+'?quality=192&format=mp4';
  const before=await call(warm+'&prepare=1',{},'HEAD');
  assert.equal(before.status,200);
  assert.equal(before.data.length,0);
  assert.equal((await call(warm)).headers.get('etag'),before.headers.get('etag'));
  assert.equal((await call(warm+'&prepare=1')).status,400);
  assert.equal((await call(warm+'&prepare=1&download=1',{},'HEAD')).status,400);
  const ext='/audio/sample%3Atrack-1';
  assert.equal((await call(ext+'?download=1')).status,200);
  exportsAllowed=false;
  assert.equal((await call('/sources')).data.items.sample.capabilities.download,false);
  assert.equal((await call(ext+'?download=1')).data.error,'SOURCE_DOWNLOAD_FORBIDDEN');
  assert.equal((await call(ext)).status,200);
});
