'use strict';
const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs/promises');
const {join}=require('node:path');
const os=require('node:os');
const {once}=require('node:events');
const {randomBytes}=require('node:crypto');
const {processFixture}=require('./native-fixture');
const {createModule}=require('../sdk/node');

// Test media: 8 s of AAC protected with CENC and a raw key, packaged as
// fMP4 (init + two segments). Regenerable with:
//   ffmpeg -f lavfi -i sine=frequency=440:duration=8 tone.m4a
//   shaka-packager "in=tone.m4a,stream=audio,init_segment=init.mp4,segment_template=seg-$Number$.m4s" \
//     --protection_scheme=cenc --enable_raw_key_encryption \
//     --keys "label=AUDIO:key_id=00112233445566778899aabbccddeeff:key=ffeeddccbbaa99887766554433221100"
const KID='00112233445566778899aabbccddeeff', KEY='ffeeddccbbaa99887766554433221100';
const PSSH='AAAANHBzc2gBAAAAEHfv7MCyTQKs4zweUuL7SwAAAAEAESIzRFVmd4iZqrvM3e7/AAAAAA==';

test('protected module playback delivers keys and CENC bytes through the core',
{skip:!process.env.RUST_CORE_BIN,timeout:90000}, async t=>{
  const fixtures=join(__dirname,'fixtures','drm');
  const init=await fs.readFile(join(fixtures,'init.mp4'));
  const segments=[await fs.readFile(join(fixtures,'seg-1.m4s')),await fs.readFile(join(fixtures,'seg-2.m4s'))];
  const received=[];
  let mode='normal';
  const track={id:'t_enc',title:'Protegida',artist:'Lumen',artists:[{id:'a_lumen',name:'Lumen'}],
    artistId:'a_lumen',duration:8,codec:'aac',
    coverUrlHi:'https://is1-ssl.mzstatic.com/image/thumb/test/2000x2000bb.jpg',
    coverMotionUrl:'https://mvod.itunes.apple.com/loop/t_enc.m3u8',
    coverMotionPoster:'https://is1-ssl.mzstatic.com/image/thumb/test/1200x1200bb.jpg',
    streamUrl:'https://outside.example.test/private.m3u8'};
  const manifest=fullId=>`<?xml version="1.0" encoding="UTF-8"?>`
    +`<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:cenc="urn:mpeg:cenc:2013" profiles="urn:mpeg:dash:profile:isoff-live:2011"`
    +` type="static" mediaPresentationDuration="PT8S" minBufferTime="PT2S">`
    +`<Period id="0" start="PT0S"><AdaptationSet id="0" contentType="audio" startWithSAP="1" segmentAlignment="true">`
    +`<ContentProtection value="cenc" schemeIdUri="urn:mpeg:dash:mp4protection:2011" cenc:default_KID="00112233-4455-6677-8899-aabbccddeeff"/>`
    +`<ContentProtection schemeIdUri="urn:uuid:1077efec-c0b2-4d02-ace3-3c1e52e2fb4b"><cenc:pssh>${PSSH}</cenc:pssh></ContentProtection>`
    +`<Representation id="0" bandwidth="98487" codecs="mp4a.40.2" mimeType="audio/mp4" audioSamplingRate="48000">`
    +`<AudioChannelConfiguration schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011" value="1"/>`
    +`<SegmentTemplate timescale="48000" initialization="audio/${fullId}?part=init" media="audio/${fullId}?part=$Number$" startNumber="1">`
    +`<SegmentTimeline><S t="0" d="288768"/><S t="288768" d="95232"/></SegmentTimeline></SegmentTemplate>`
    +`</Representation></AdaptationSet></Period></MPD>`;
  const handlers={
    search:({q})=>({tracks:'protegida'.includes(q.toLowerCase())?[track]:[]}),
    list:({kind,offset=0,limit=200})=>kind==='tracks'?{total:1,items:[track],offset,limit}:null,
    featured:()=>({albums:[],artists:[],playlists:[]}),
    detail:({kind,id})=>kind==='tracks'&&id===track.id?{...track,tracks:undefined}:null,
    playback:({id,query})=>{
      if(id!==track.id||mode==='free')return null;
      const fullId=encodeURIComponent(query.get('core')+':'+id);
      if(mode==='bad')return {drm:'clearkey',keys:{'0011':KEY},manifest:manifest(fullId)};
      if(mode==='wrong')return {drm:'widevine',keys:{[KID]:KEY},manifest:manifest(fullId)};
      return {drm:'clearkey',keys:{[KID]:KEY},manifest:manifest(fullId),info:{codec:'mp4a.40.2',bitrate:96,sampleRate:48000}};
    },
    audio:({id,query})=>{
      received.push(query.toString());
      const part=query.get('part');
      const data=part==='init'?init:segments[Number(part)-1];
      return data?{type:'video/mp4',data,etag:'"cenc-1"'}:null;
    },
  };
  const key=randomBytes(20).toString('hex');
  const server=createModule({name:'Protegida',token:key,handlers});
  server.listen(0,'127.0.0.1');
  await once(server,'listening');
  t.after(async()=>{server.closeAllConnections();await new Promise(r=>server.close(r))});
  const root=await fs.mkdtemp(join(os.tmpdir(),'dm-drm-'));
  const config=join(root,'sources.json');
  await fs.writeFile(join(root,'key'),key);
  await fs.writeFile(config,JSON.stringify({version:1,library:{enabled:false},external:{enabled:true},defaultSource:'sample',
    sources:[{id:'sample',name:'Protegida',origin:'http://127.0.0.1:'+server.address().port,type:'http',tokenFile:'key'}]}));
  const service=await processFixture(t,root,{SOURCES_FILE:config});
  t.after(async()=>{await fs.rm(root,{recursive:true,force:true})});
  const pass=randomBytes(20).toString('hex');
  service.cli(['user','add','admin','--admin','--password-stdin'],pass+'\n');
  await service.start();
  const token=(await service.login('admin',pass)).data.session.token;
  const ask=body=>service.call('/playback',{token,body});

  await t.test('descriptor with ClearKey keys and the protected manifest', async()=>{
    const drm=await ask({trackId:'sample:t_enc'});
    assert.equal(drm.status,200);
    assert.equal(drm.data.trackId,'sample:t_enc');
    assert.equal(drm.data.kind,'dash');
    assert.equal(drm.data.drm,'clearkey');
    assert.equal(drm.data.format,'cenc');
    assert.deepEqual(drm.data.keys,{[KID]:KEY});
    assert.match(drm.data.manifest,/initialization="audio\/sample%3At_enc\?part=init"/);
    assert.equal(drm.data.info.provider,'sample');
    assert.equal(drm.data.info.codec,'mp4a.40.2');
    assert.equal(drm.data.info.sampleRate,48000);
    assert.ok(received.length===0,'the descriptor answer alone must not fetch segments');
  });

  await t.test('animated artwork fields reach the catalog and the motion route', async()=>{
    const detail=await service.call('/catalog/tracks/sample%3At_enc',{token});
    assert.equal(detail.status,200);
    assert.equal(detail.data.coverUrlHi,track.coverUrlHi);
    assert.equal(detail.data.coverMotionUrl,track.coverMotionUrl);
    assert.equal(detail.data.coverMotionPoster,track.coverMotionPoster);
    assert.equal(detail.data.streamUrl,undefined,'private module URLs never reach the catalog');
    const motion=await service.call('/catalog/tracks/sample%3At_enc/motion',{token});
    assert.equal(motion.status,200);
    assert.equal(motion.data.id,'sample:t_enc');
    assert.equal(motion.data.coverMotionUrl,track.coverMotionUrl);
    assert.equal(motion.data.coverMotionPoster,track.coverMotionPoster);
    assert.equal(motion.data.coverMotionTallUrl,undefined);
  });

  await t.test('modules without protected playback keep the progressive descriptor', async()=>{
    mode='free';
    try{
      const plain=await ask({trackId:'sample:t_enc',quality:'320'});
      assert.equal(plain.status,200);
      assert.equal(plain.data.kind,'progressive');
      assert.equal(plain.data.delivery,'module');
      assert.equal(plain.data.drm,undefined);
      assert.equal(plain.data.keys,undefined);
      assert.match(plain.data.audioUrl,/audio\/sample%3At_enc\?quality=320/);
    }finally{mode='normal'}
  });

  await t.test('segments reach the module with the whole original query', async()=>{
    const seg=await service.call('/audio/sample%3At_enc?part=init',{token,headers:{Range:'bytes=0-63'}});
    assert.equal(seg.status,206);
    assert.equal(seg.headers.get('content-type'),'video/mp4');
    assert.equal(Buffer.from(seg.data).byteLength,64);
    assert.ok(received.some(q=>q.includes('part=init')&&q.includes('quality=original')));
    const media=await service.call('/audio/sample%3At_enc?part=1',{token});
    assert.equal(media.status,200);
    assert.equal(Buffer.from(media.data).byteLength,segments[0].length);
  });

  await t.test('malformed descriptors are rejected without leaking keys', async()=>{
    for(const m of ['bad','wrong']){
      mode=m;
      try{
        const res=await ask({trackId:'sample:t_enc'});
        assert.equal(res.status,502,m);
        const body=JSON.stringify(res.data);
        assert.ok(!body.includes(KEY),m);
        assert.ok(!body.includes('Protegida'),m);
      }finally{mode='normal'}
    }
  });

  await t.test('an unavailable module fails visibly, never as plain audio', async()=>{
    server.closeAllConnections();
    await new Promise(r=>server.close(r));
    const res=await ask({trackId:'sample:t_enc'});
    assert.ok([502,503].includes(res.status));
  });
});
