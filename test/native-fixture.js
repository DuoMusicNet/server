'use strict';
const fs = require('node:fs/promises');
const { spawn, execFileSync } = require('node:child_process');
const net = require('node:net');
const { once } = require('node:events');
const { setTimeout: delay } = require('node:timers/promises');
const path = require('node:path');
const assert = require('node:assert/strict');

async function port() {
  const listener=net.createServer().listen(0,'127.0.0.1');
  await once(listener,'listening');
  const port=listener.address().port;
  await new Promise(resolve=>listener.close(resolve));
  return '127.0.0.1:'+port;
}
async function request(base, route, {method, token, body, headers={}}={}) {
  const r=await fetch(base+route, {
    method:method || (body===undefined?'GET':'POST'),
    headers:{...(token?{Authorization:'Bearer '+token}:{}),...(body===undefined?{}:{'content-type':'application/json'}),...headers},
    body:body===undefined?undefined:JSON.stringify(body),signal:AbortSignal.timeout(20000)
  });
  const raw=Buffer.from(await r.arrayBuffer());
  const data=raw.length && r.headers.get('content-type')?.includes('application/json') ? JSON.parse(raw) : raw;
  return {status:r.status,data,headers:r.headers};
}
async function processFixture(t, root, extra={}) {
  await fs.mkdir(root,{recursive:true});
  const address=await port(),origin='http://'+address;
  const env={PATH:process.env.PATH,DATA_DIR:root,CORE_LISTEN:address,
    MUSIC_DIR:path.join(root,'music'),PUBLIC_URL:origin,SCAN_INTERVAL_SECONDS:'0',...extra};
  const argv=[];
  let child;
  const bin=process.env.RUST_CORE_BIN;
  const base=origin+'/api/v1';
  const stop=async()=>{
    if(!child||child.exitCode!==null||child.signalCode)return;
    const exited=once(child,'exit');
    child.kill('SIGTERM'); await exited;
  };
  t.after(stop);
  const start=async()=>{
    let logs='';
    child=spawn(bin,argv,{env,stdio:['ignore','ignore','pipe']});
    child.stderr.on('data',v=>logs+=v);
    for(let i=0;i<500;i++){
      if(child.exitCode!==null)throw Error('Startup failed '+logs);
      try {
        const {status,data}=await request(origin,'/health');
        if(status===200 && !data.scanning)return;
      } catch{}
      await delay(25);
    }
    throw Error('Readiness timeout '+logs);
  };
  return {env,start,stop,origin,base,call:(route,options)=>request(base,route,options),
    cli:(args,input='')=>execFileSync(bin,[...argv,...args],{env,input,encoding:'utf8'}),
    login:async(username,password,transport='bearer')=>{
      const r=await request(base,'/auth/login',{body:{username,password,transport}});
      assert.equal(r.status,200,'login for '+username+': '+r.status); return r;
    }};
}
async function song(file,title,extra=[]){
  await fs.mkdir(path.dirname(file),{recursive:true});
  execFileSync('ffmpeg',['-v','error','-y','-nostdin','-f','lavfi','-i','anullsrc=r=44100:cl=stereo:d=1',
    '-metadata','title='+title,'-metadata','album=Viaje','-metadata','artist=Sol','-c:a','flac',...extra,file]);
}
module.exports={processFixture,request,song,delay,port};
