// No browser required: exercise the real embedded UI against a controlled transport.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
const html=fs.readFileSync(new URL('../src/dashboard.html',import.meta.url),'utf8');
const script=html.split('<script>')[1].split('</script>')[0];
class Node {
 constructor(tag='div'){this.tagName=tag;this.children=[];this.dataset={};this.disabled=false;this.open=false;this.textContent='';this.id='';}
 append(...nodes){this.children.push(...nodes)}
 replaceChildren(...nodes){this.children=nodes}
 showModal(){this.open=true}
 close(){this.open=false}
}
const nodes=new Map();const buttons=[];
for(const id of ['connect','confirm-yes','confirm-no','cleanup']){const n=new Node('button');n.id=id;nodes.set(id,n);buttons.push(n)}
const snapshot={storage_failed:false,memory:{used:1,total:2,available:1,swap_used:0,safety_margin:0},cpu_percent:0,jobs:[],services:[],unknown:[]};
let statusFail=false,hold=null,calls=0,toolResult={status:'OK'};
const context=vm.createContext({console,Set,Date,JSON,Error,location:{hash:'',pathname:'/'},history:{replaceState(){}},sessionStorage:{getItem(){return 'test'},setItem(){}},setInterval(){},document:{getElementById(id){if(!nodes.has(id))nodes.set(id,new Node());return nodes.get(id)},createElement(tag){const n=new Node(tag);if(tag==='button')buttons.push(n);return n},querySelectorAll(selector){return selector==='button'?buttons:[]}},fetch:async(path,opts)=>{
 if(path==='/api/status')return {ok:!statusFail,status:401,json:async()=>structuredClone(snapshot)};
 calls++;if(hold)await hold.promise;
 return {ok:true,json:async()=>({result:{isError:false,structuredContent:toolResult}})};
}});
vm.runInContext(script,context);await new Promise(setImmediate);
assert.equal(nodes.get('cleanup').disabled,false,'online controls enabled');
assert.match(nodes.get('memory-note').textContent,/系統記憶體壓力：未取得/);
snapshot.memory.pressure='warning';await vm.runInContext('refresh()',context);
assert.match(nodes.get('memory-note').textContent,/系統記憶體壓力：警告/);
assert.equal(calls,0,'pressure cannot trigger a service action');
let resolve;hold={promise:new Promise(r=>resolve=r)};
const one=vm.runInContext("action('services.start',{service_id:'demo'})",context);
await new Promise(setImmediate);
assert.equal(nodes.get('cleanup').disabled,true,'pending operation disables controls');
await vm.runInContext("action('services.start',{service_id:'demo'})",context);
assert.equal(calls,1,'duplicate click causes exactly one transport request');
resolve();await one;hold=null;
assert.equal(nodes.get('cleanup').disabled,false);
toolResult={results:[{service:'demo',result:'STOP_INCOMPLETE'}]};
await vm.runInContext("action('runtime.cleanup',{})",context);
assert.match(nodes.get('notice').textContent,/部分服務未能停止/,'cleanup failure must not claim successful stop');
statusFail=true;await vm.runInContext('refresh()',context);
assert.equal(nodes.get('cleanup').disabled,true);
assert.match(nodes.get('connection').textContent,/上次資料/);
const before=calls;await vm.runInContext("action('runtime.cleanup',{})",context);assert.equal(calls,before,'offline action makes no request');
statusFail=false;snapshot.storage_failed=true;await vm.runInContext('refresh()',context);
assert.equal(nodes.get('cleanup').disabled,true,'storage fault disables controls even while online');
snapshot.storage_failed=false;await vm.runInContext('refresh()',context);assert.equal(nodes.get('cleanup').disabled,false);assert.match(nodes.get('notice').textContent,/已連線/,'successful reconnect clears obsolete fault message');
snapshot.read_only=true;await vm.runInContext('refresh()',context);
assert.equal(nodes.get('cleanup').disabled,true,'observer cannot invoke controls');
const observed=calls;await vm.runInContext("action('runtime.cleanup',{})",context);assert.equal(calls,observed);
snapshot.read_only=false;await vm.runInContext('refresh()',context);
for(const [resource,pressure,expected] of [['memory_pressure','warning','系統記憶體壓力過高（warning）'],['group_isolation',undefined,'跨組重載隔離生效'],['custom_gate',undefined,'custom_gate']]){
 toolResult={status:'BLOCKED_RESOURCE',resource,...(pressure?{pressure}:{})};
 await vm.runInContext("action('services.start',{service_id:'demo'})",context);
 assert.ok(nodes.get('notice').textContent.includes(expected),resource+' notice mismatch');
 assert.ok(!nodes.get('notice').textContent.includes('undefined'),resource+' notice had undefined');
 snapshot.jobs=[{runtime_id:'rt-'+resource,status:'BLOCKED_RESOURCE',request:{agent:'t',job_id:'j-'+resource,requires:['demo']},result:toolResult}];
 await vm.runInContext('refresh()',context);
 const rendered=JSON.stringify(nodes.get('jobs').children);
 assert.ok(rendered.includes(expected),resource+' job card mismatch');
 assert.ok(!rendered.includes('undefined'),resource+' job card had undefined');
}
console.log('PASS: observer read-only controls, pending/duplicate, cleanup failure, offline, expired token, storage fault, reconnect, memory_pressure, group_isolation, and unknown resource UI behavior');
