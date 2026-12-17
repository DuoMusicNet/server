'use strict';
const {existsSync,readdirSync}=require('node:fs');
const {join,resolve}=require('node:path');
const {spawnSync}=require('node:child_process');
const root=resolve(__dirname,'..');
const bin=resolve(process.env.RUST_CORE_BIN||join(process.env.CARGO_TARGET_DIR||join(root,'core-rust','target'),'release','duomusic-core'));
if(!existsSync(bin))throw new Error('Build duomusic-core first or set RUST_CORE_BIN.');
const tests=readdirSync(join(root,'test')).filter(file=>file.endsWith('.test.js')).map(file=>join(root,'test',file));
const child=spawnSync(process.execPath,['--test','--test-concurrency=3',...tests],{
 cwd:root,env:{...process.env,RUST_CORE_BIN:bin,NATIVE_CATALOG:'true',CONNECT_DISABLED:'true'},stdio:'inherit'
});
if(child.error)throw child.error;
process.exitCode=child.status??1;
