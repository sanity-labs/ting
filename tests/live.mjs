// Browser-compatible application client, launched by e2e.py against its own daemon.
import {proof} from "./proof.mjs";
import assert from "node:assert/strict";
import { once } from "node:events";
import { randomUUID } from "node:crypto";

const ting = process.argv[2];
const { TING_URL: url, TING_TOKEN: token } = process.env;
const identity = "live:app";
async function call(path, body, method = "POST", who = identity, credential = token) {
  const headers={Authorization:"Bearer "+credential,"X-Ting-Identity":who,
    "Idempotency-Key": randomUUID(), "Content-Type":"application/json"};
  if (!path.startsWith("admin/")) Object.assign(headers,await proof(method,new URL(url).host,"/v1/"+path,headers,JSON.stringify(body)));
  const response = await fetch(url + "/v1/" + path, {method,body:JSON.stringify(body),headers});
  const value = await response.json();
  assert.equal(response.status, 200, JSON.stringify(value));
  return value;
}

async function connect() {
  const socket = new WebSocket(url.replace(/^http/, "ws") + "/v1/live");
  const queue = [], waiting = [];
  socket.onmessage = e => {
    const v = JSON.parse(e.data);
    if (waiting.length) waiting.shift()(v);
    else queue.push(v);
  };
  await once(socket, "open");
  const send = v => socket.send(JSON.stringify(v));
  send({token, identity,proof:await proof("GET",new URL(url).host,"/v1/live",
    {authorization:"Bearer "+token,"x-ting-identity":identity})});
  async function next() {
    if (queue.length) return queue.shift();
    const timer = setTimeout(() => assert.fail("Timed out waiting for live response"), 4000);
    try { return await new Promise(resolve => waiting.push(resolve)); }
    finally { clearTimeout(timer); }
  }
  return {socket, send, next};
}

const base = "tings/" + ting;
const me = await call("connect",{instance:"app", tings:[ting]});
const other = (await call("tings", {title: "Other"})).id;
await call("tings/" + other + "/join", {}, "PUT");
await call(base + "/exec", {script: "echo start >/a"});
const ledger = {type:"messages",ting,limit:2,bodies:true};
const tree = {type:"resources",ting,path:"/*",include:["workflow","messages"]};
const {socket, send, next} = await connect();
const initial = {tree, ledger, doc:{type:"resource",ting,path:"/a",include:["content"]},
  board:{type:"workflows",ting}, versions:{type:"history",ting}, ops:{type:"events",ting},
  results:{type:"search",ting,text:"start"}};
send({replace:initial,generation:1});
function index(batch) {
  assert.ok(batch.changes,JSON.stringify(batch));
  for (const v of batch.changes) assert.ok(!v.error, JSON.stringify(v));
  return Object.fromEntries(batch.changes.map(v=>[v.view,v]));
}
const first = index(await next());
assert.deepEqual(first.ledger.snapshot,[]);
assert.equal(first.versions.snapshot.length,1);
assert.equal(first.results.snapshot.length,1);
const id = first.tree.snapshot[0].id;
assert.equal(first.doc.snapshot[0].content,"start\n");
assert.equal(first.tree.snapshot[0].messages.count,0);
const views = {...initial, tree:{...tree,limit:50,include:["messages","workflow"]},
  pinned:{type:"resource",ting,id,include:["content"]},
  other:{...ledger, ting:other}, catalog:{type:"tings"}, actors:{type:"actors",ting,filter:"connected"}};
send({replace:views,generation:2});
const opened={};
for (let i=0; i<3;i++) Object.assign(opened,index(await next()));
assert.deepEqual(Object.keys(opened).sort(),["actors","catalog","other","pinned"]);
assert.equal(opened.catalog.snapshot.filter(s=>s.joined).length,2);
await call(base, {welcome:"Read /a"}, "PATCH");
const welcome = index(await next()).catalog;
assert.equal(welcome.upsert.find(s=>s.id===ting).welcome,"Read /a");
send({open:{bad:{...ledger,before:4}},close:["tree"]});
assert.equal((await next()).error,"invalid_input"); // edits are atomic
await call(base+"/exec", {script:"echo finish >/a; mv /a /b; ting send --to /b --tldr updated"});
let update=await next();
if (!update.ting) update=await next();
assert.equal(update.generation,2);
const moved=index(update);
assert.equal(moved.tree.upsert[0].messages.count,1);
assert.equal(moved.tree.upsert[0].path,"/b");
assert.equal(moved.pinned.upsert[0].content,"finish\n");
assert.deepEqual(moved.doc.remove,[id]);
assert.deepEqual(moved.results.remove,[id]);
assert.equal(moved.ledger.append[0].tldr,"updated");
assert.equal(moved.ops.append.length,2);
const wf=await call(base+"/resources",{op:"workflow",query:{kind:"start",target:"/b"}});
const started=index(await next());
assert.equal(started.board.upsert[0].id,wf.id);
assert.equal(started.tree.upsert[0].workflow.id,wf.id);
await call(base+"/resources",{op:"workflow",query:{kind:"update",id:wf.id,state:"completed"}});
const done=index(await next());
assert.deepEqual(done.board.remove,[wf.id]);
assert.equal(done.tree.upsert[0].workflow,null);

send({open:{doc:{type:"resource",ting,path:"/b"}, feed:{type:"feed"}},close:["ops","tree","board","results","versions","pinned"]});
const opened2={...index(await next()),...index(await next())};
assert.deepEqual(Object.keys(opened2).sort(),["doc","feed"]);
const agent=await call("connect",{instance:"test",tings:[ting]},"POST","live:peer");
assert.equal(index(await next()).actors.upsert[0].connected,true);
const dm=await call(base+"/messages",{to:[me.actor_id],tldr:"direct",body:"details"},"POST","live:peer");
let delivered=false, visible=false;
while (!delivered || !visible) {
  const changes=index(await next());
  if (changes.feed) delivered=changes.feed.append[0].tldr==="direct";
  if (changes.ledger) visible=changes.ledger.append[0].body==="details";
}
assert.equal((await call("feed/poll",undefined,"GET")).events[0].sender,agent.actor_id);
const hits={type:"messages",ting,thread:dm.id,search:"details"};
send({replace:{hits}});
assert.deepEqual(index(await next()).hits.snapshot.map(r=>r.id),[dm.id]);
await call(base+"/messages",{to:["/"],tldr:"details"});
await call(base+"/messages",{reply_to:dm.reference,tldr:"no match"});
const reply=await call(base+"/messages",{reply_to:dm.reference,tldr:"reply",body:"more details"});
const matched=index(await next()).hits.append;
assert.deepEqual(matched.map(r=>r.id),[reply.id]);
assert.ok(!("body" in matched[0]));
send({replace:{ledger,other:views.other}});
const reopened={...index(await next()),...index(await next())};
assert.equal(reopened.ledger.snapshot.at(-1).id,reply.id);
await call("tings/"+other+"/messages",{to:["/"],tldr:"second ting"});
let second=await next();
if (!second.ting) second=await next();
assert.equal(index(second).other.append[0].tldr,"second ting");
const script=Array.from({length:509},(_,i)=>"ting send --to /b --tldr row"+i).join("; ");
await call(base+"/exec",{script});
const rows=[];
let position;
while (rows.length<509) {
  const changes=index(await next());
  assert.deepEqual(Object.keys(changes),["ledger"]);
  rows.push(...changes.ledger.append);
  position=changes.ledger.through;
}
assert.deepEqual(rows.map(r=>r.tldr),Array.from({length:509},(_,i)=>"row"+i));
const latest=await call("query",ledger);
assert.deepEqual(latest.items,rows.slice(-2));
const older=await call("query",{...ledger,before:latest.items[0].seq});
assert.deepEqual(older.items,rows.slice(-4,-2));
socket.close();
await call(base+"/messages",{to:["/"],tldr:"offline"});
await call(base, {slug:"old-review"}, "PATCH");
await call(base, {slug:"review"}, "PATCH");
const resumed=await connect();
resumed.send({replace:{ledger:{...ledger,ting:"old-review",after:position}}});
const replay=await resumed.next();
assert.equal(replay.ting,ting);
assert.match(replay.warnings[0], /'old-review' is deprecated.*'review'/);
assert.deepEqual(index(replay).ledger.append.map(r=>r.tldr),["offline"]);
await call(base, {slug:"renamed"}, "PATCH");
await call("tings/renamed/messages",{to:["/"],tldr:"after rename"});
assert.equal(index(await resumed.next()).ledger.append[0].tldr,"after rename");
await call(base+"/join",undefined,"DELETE");
const lost=(await resumed.next()).changes[0];
assert.equal(lost.closed,true);
assert.equal(lost.error,"forbidden");
await call("admin/tokens/"+token.split(".")[0],undefined,"DELETE",identity,process.env.TING_ADMIN_TOKEN);
assert.equal((await resumed.next()).error,"unauthorized");
