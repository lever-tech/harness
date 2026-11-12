// The page itself: one core, one stream, and the messages it sends. The core
// here is a model small enough to read, so what the page says to it is what a
// test asserts — the ABI's own tests live in `web/lh.test.mjs`.
import assert from "node:assert/strict";
import test from "node:test";
import { Clock } from "./clock.test.mjs";
import { pathId, start } from "./app.mjs";
import { baseOf } from "./transport.mjs";
import { hop, target } from "./boot.mjs";
import { find, page } from "./dom.test.mjs";

const labels={send:"send",skip:"skip",latest:"latest",prompt:"message",transcript:"conversation",status:"status",copy:"copy",save:"save",copied:"copied",copy_failed:"copy failed"};
const row=(id,text)=>({id,kind:"paragraph",space:"text",runs:[{s:"plain",t:text}],links:[]});
function packet(rows=[],extra={}) {return {commands:[],doc:{schema:2,gen:1,window_first:0,first_changed:rows[0]?.id??null,rows,live:null,earlier:null},ui:{schema:2,gen:1,title:"literal title",banner:[],identity:{incarnation:"",run:null,seen:0},turn:{busy:false},status:[],session:{},prompt:{changed:false,text:null,cursor:0,conflict:false},can_send:true,send:{type:"send"},queued:{count:0},pick:null,approval:null,bound:[{code:"esc"}],labels,...extra}};}
function harness(core) {
  const p=page();let listener;const frames=[];let paints=0;
  const wire={base:"/s/literal",request:async()=>({ok:true,text:async()=>"{}"}),stream:async options=>{listener=options;},prompt:async()=>({ok:true}),answer:async()=>({ok:true}),cancelRun:async()=>({ok:true}),receive:async()=>"recipient",acknowledge:async()=>{}};
  return { ...p,wire,frames,get listener(){return listener;},get paints(){return paints;},flush(){const scheduled=frames.splice(0);for(const fn of scheduled){paints++;fn();}},options:{...p,wire,core,clock:new Clock(),location:{pathname:"/s/literal/"},requestAnimationFrame:fn=>{frames.push(fn);return frames.length;},cancelAnimationFrame:()=>{}} };
}
test("H6 folds 1000 ordered events exactly once and paints once per RAF",async()=>{
  const seen=[];let disposed=0;const core={step:message=>{seen.push(message);return packet(message.type==="authority"?[row(message.event.rank,`literal${message.event.rank}`)]:[]);},dispose:()=>{disposed++;}};
  const h=harness(core);const stop=await start(h.options);h.flush();
  const before=h.paints;
  for(let rank=0;rank<1000;rank++)h.listener.onEvent({type:"literal",rank});
  assert.deepEqual(seen.filter(message=>message.type==="authority").map(message=>message.event.rank),Array.from({length:1000},(_,rank)=>rank));assert.equal(h.frames.length,1);h.flush();assert.equal(h.paints,before+1);
  assert.match(h.root.textContent,/literal0/);assert.match(h.root.textContent,/literal999/);stop();assert.equal(disposed,1);
});
test("stop and send-now clicks forward the displayed target until the replacement UI is painted",async()=>{
  for(const replacement of [
    {incarnation:"old-owner",run:9007199254740994n},
    {incarnation:"new-owner",run:9007199254740993n},
  ]) {
    const original={incarnation:"old-owner",run:9007199254740993n};
    let current=original;const actions=[];
    const core={step:message=>{
      if(message.type==="authority")current=replacement;
      if(message.type==="act")actions.push(message.action);
      return packet([],{send:{type:"send_now",...current},status:[
        {text:"literal stop",style:"secondary",action:{type:"cancel",...current}},
        {text:"literal send queued",style:"secondary",action:{type:"send_now",...current}},
      ]});
    },dispose(){}};
    const h=harness(core);const stop=await start(h.options);h.flush();
    const click=()=>{
      find(h.root,node=>node.textContent==="literal stop").fire("click");
      find(h.root,node=>node.textContent==="literal send queued").fire("click");
      find(h.root,node=>node.className==="lh-send").fire("click");
    };
    h.listener.onEvent({type:"control"});
    assert.equal(h.frames.length,1,"replacement is folded but not painted");
    click();
    assert.deepEqual(actions,[
      {type:"cancel",incarnation:"old-owner",run:9007199254740993n},
      {type:"send_now",incarnation:"old-owner",run:9007199254740993n},
      {type:"send_now",incarnation:"old-owner",run:9007199254740993n},
    ]);
    h.flush();click();
    assert.deepEqual(actions.slice(3),[
      {type:"cancel",...replacement},
      {type:"send_now",...replacement},
      {type:"send_now",...replacement},
    ]);
    stop();
  }
});

test("a cancel that leaves children running hands their count to the core",async()=>{
  for(const [answer,reply] of [[{ok:true,children:2},{type:"stopping",reply:2}],[{ok:true,children:0},{type:"ok"}],[{ok:false},{type:"ok"}]]) {
    const done=[];let sent=false;
    const core={step:message=>{
      if(message.type==="done")done.push(message);
      const commands=sent?[]:[{type:"cancel",id:5,incarnation:"owner",run:7}];sent=true;
      return {...packet(),commands};
    },dispose(){}};
    const h=harness(core);h.wire.cancelRun=async()=>answer;h.options.wire=h.wire;
    const stop=await start(h.options);
    await new Promise(resolve=>setImmediate(resolve));
    assert.deepEqual(done,[{type:"done",id:5,reply}]);stop();
  }
});
test("one physical Escape produces one core key route",async()=>{
  const seen=[];const core={step:message=>{seen.push(message);return packet();},dispose(){}};
  const h=harness(core);const stop=await start(h.options);h.flush();
  const field=find(h.root,node=>node.tagName==="textarea");field.fire("keydown",{key:"Escape"});
  h.document.activeElement=field;h.document.listeners.get("keydown")?.({key:"Escape",preventDefault(){}});
  assert.equal(seen.filter(message=>message.type==="key").length,1);stop();
});
test("only successfully folded retained recovery is acknowledged, never during IME",async()=>{
  let ack=0;let failed=false;let disposed=0;const seen=[];
  // Keep permanent failure: cleanup must not depend on a working reducer.
  const core={step:message=>{seen.push(message);if(failed)throw new Error("FoldRefused");return packet([],{delivery_ack:message.type==="authority"?{incarnation:"i",recipient:"r",generation:9}:null});},dispose(){disposed++;}};
  const h=harness(core);h.wire.acknowledge=async()=>{ack++;};const stop=await start(h.options);h.flush();
  const stream=h.listener;
  const field=find(h.root,node=>node.tagName==="textarea");field.fire("compositionstart");stream.onEvent({type:"delivery"});await Promise.resolve();assert.equal(ack,0);
  failed=true;assert.throws(()=>stream.onEvent({type:"delivery"}),/FoldRefused/);assert.equal(ack,0);
  const calls=seen.length;stop();stop();
  assert.equal(seen.length,calls,"shutdown never folds another message into the broken core");
  assert.equal(disposed,1);assert.equal(stream.signal.aborted,true);assert.equal(h.document.listeners.size,0);assert.equal(ack,0);
});
test("nested session URL names the complete canonical page",()=>{assert.equal(pathId({pathname:"/s/parent/child/app.html"}),"parent/child");assert.equal(baseOf("/s/parent/child/"),"/s/parent/child");});

test("IME reconciliation precedes ACK; a lost ACK retries proof without re-sending input",async()=>{
  let applied=false;let attempts=0;let sends=0;const seen=[];
  const ack={incarnation:"i",recipient:"r",generation:9};
  const core={step:message=>{seen.push(message);if(message.type==="authority")applied=true;return packet([],{delivery_ack:applied?ack:null});},dispose(){}};
  const h=harness(core);h.wire.prompt=async()=>{sends++;return {};};h.wire.acknowledge=async(proof)=>{assert.deepEqual(proof,ack);attempts++;if(attempts===1)throw new Error("LostAck");};
  const stop=await start(h.options);h.flush();const field=find(h.root,node=>node.tagName==="textarea");
  field.fire("compositionstart");field.value="composed é中";h.listener.onEvent({type:"delivery"});assert.equal(attempts,0);
  field.fire("compositionend");await new Promise(resolve=>setImmediate(resolve));assert.equal(attempts,1);
  assert.deepEqual(seen.find(message=>message.type==="reconcile"),{type:"reconcile",base:"",text:"composed é中"});
  h.listener.onEvent({type:"delivery"});await new Promise(resolve=>setImmediate(resolve));assert.equal(attempts,2);assert.equal(sends,0);stop();
});
test("page completes the originating command before navigation and reports uncertain failure exactly once",async()=>{
  for(const outcome of ["navigate","uncertain","rejected"]) {
    const order=[];let sent=0;let emitted=false;
    const core={step:message=>{if(message.type==="done"||message.type==="failed")order.push(message);const p=packet();if(message.type==="act"&&!emitted){emitted=true;p.commands=[{type:"submit",id:7,text:"literal original",incarnation:"i",run:3,seen:19}];}return p;},dispose(){}};
    const h=harness(core);h.options.window={location:{assign:path=>order.push(path)}};
    h.wire.prompt=async(text,target)=>{sent++;assert.equal(text,"literal original");assert.deepEqual(target,{incarnation:"i",run:3,seen:19});if(outcome==="navigate")return {navigate:"/s/next/"};const error=new Error("Network");error.uncertain=outcome==="uncertain";throw error;};
    const stop=await start(h.options);h.flush();find(h.root,node=>node.className==="lh-send").fire("click");await new Promise(resolve=>setImmediate(resolve));
    assert.equal(sent,1);assert.equal(order[0].id,7);
    if(outcome==="navigate"){assert.equal(order[0].type,"done");assert.equal(order[1],"/s/next/");}
    else {assert.deepEqual(order,[{type:"failed",id:7,error:"Network",uncertain:outcome==="uncertain"}]);}
    stop();
  }
});

test("rewind returns a multiline prompt only to the requester before or after reseed, without reload or resubmit",async()=>{
  for(const resultFirst of [false,true]) {
    const text="private first é中\nprivate second\n\nprivate last";
    const seen=[];let emitted=false;let sends=0;let reloads=0;let navigations=0;let resolve;
    const requester={step:message=>{
      seen.push(message);const p=packet();
      if(message.type==="act"&&!emitted){emitted=true;p.commands=[{type:"command",id:17,command:{name:"rewind",arg:"2"},incarnation:"owner",run:null,seen:19}];}
      if(message.type==="done"){
        assert.deepEqual(message,{type:"done",id:17,reply:{type:"rewound",reply:text}});
        p.ui.prompt={changed:true,text,cursor:new TextEncoder().encode(text).length,conflict:false};
      }
      return p;
    },dispose(){}};
    const observed=[];const observer={step:message=>{observed.push(message);return packet();},dispose(){}};
    const h=harness(requester);const other=harness(observer);
    h.options.window={location:{reload:()=>{reloads++;},assign:()=>{navigations++;}}};
    h.wire.prompt=(body,target)=>{
      sends++;assert.equal(body,"/rewind 2");
      assert.deepEqual(target,{incarnation:"owner",run:null,seen:19});
      return new Promise(done=>{resolve=done;});
    };
    const stop=await start(h.options);const stopOther=await start(other.options);h.flush();other.flush();
    find(h.root,node=>node.className==="lh-send").fire("click");
    const reseed=()=>{
      const reset={type:"reset",snapshot:{incarnation:"owner"}};
      const note={type:"notice",level:"detail",text:"dropped 2 prompts"};
      for(const event of [reset,note]){h.listener.onEvent(event);other.listener.onEvent(event);}
    };
    if(!resultFirst)reseed();
    // Even an unwanted navigation field cannot discard a private rewind return.
    resolve({ok:true,rewound:text,reload:true,navigate:"/s/unwanted/"});
    await new Promise(done=>setImmediate(done));
    if(resultFirst)reseed();
    h.flush();other.flush();
    assert.equal(find(h.root,node=>node.tagName==="textarea").value,text);
    assert.equal(find(other.root,node=>node.tagName==="textarea").value,"");
    assert.equal(seen.filter(message=>message.type==="done").length,1);
    assert.equal(observed.filter(message=>message.type==="done").length,0);
    assert.equal(JSON.stringify(observed).includes("private first"),false);
    assert.equal(other.root.textContent.includes("private first"),false);
    assert.equal(sends,1);assert.equal(reloads,0);assert.equal(navigations,0);stop();stopOther();
  }
});
test("rewind completion does not replace newer textarea typing or move its caret",async()=>{
  const text="returned first\nreturned second";let resolve;let emitted=false;let draft="";const recovered=[];
  const core={step:message=>{
    const p=packet();
    if(message.type==="act"&&!emitted){emitted=true;p.commands=[{type:"command",id:21,command:{name:"rewind",arg:"1"},incarnation:"owner",run:null,seen:19}];}
    if(message.type==="edit"){assert.equal(message.start,0);draft=message.text;}
    if(message.type==="done"){
      assert.deepEqual(message,{type:"done",id:21,reply:{type:"rewound",reply:text}});
      recovered.push(message.reply.reply);assert.notEqual(draft,"");
    }
    return p;
  },dispose(){}};
  const h=harness(core);h.wire.prompt=()=>new Promise(done=>{resolve=done;});
  const stop=await start(h.options);h.flush();find(h.root,node=>node.className==="lh-send").fire("click");
  const field=find(h.root,node=>node.tagName==="textarea");field.value="newer é中\ntyping";field.setSelectionRange(3,3);field.fire("input");
  resolve({ok:true,rewound:text});await new Promise(done=>setImmediate(done));
  assert.equal(field.value,"newer é中\ntyping");assert.equal(field.selectionStart,3);assert.equal(field.selectionEnd,3);
  assert.deepEqual(recovered,[text]);stop();
});
test("rewind during IME uses existing reconciliation without replacing composition",async()=>{
  const text="returned first\nreturned second";const composed="new composed é中\nall lines";
  const seen=[];const history=[];let emitted=false;let resolve;let returned=false;
  const core={step:message=>{
    seen.push(message);const p=packet();
    if(message.type==="act"&&!emitted){emitted=true;p.commands=[{type:"command",id:23,command:{name:"rewind",arg:"1"},incarnation:"owner",run:null,seen:19}];}
    if(message.type==="done"){
      assert.deepEqual(message,{type:"done",id:23,reply:{type:"rewound",reply:text}});returned=true;history.push(text);
      p.ui.prompt={changed:true,text,cursor:text.length,conflict:false};
    }
    if(message.type==="reconcile"){
      assert.equal(returned,true);assert.deepEqual(message,{type:"reconcile",base:"",text:composed});history.push(message.text);
      p.ui.prompt={changed:true,text,cursor:text.length,conflict:false};
    }
    return p;
  },dispose(){}};
  const h=harness(core);h.wire.prompt=()=>new Promise(done=>{resolve=done;});
  const stop=await start(h.options);h.flush();find(h.root,node=>node.className==="lh-send").fire("click");
  const field=find(h.root,node=>node.tagName==="textarea");field.fire("compositionstart");field.value=composed;field.setSelectionRange(4,4);
  resolve({ok:true,rewound:text});await new Promise(done=>setImmediate(done));
  assert.equal(field.value,composed);assert.equal(field.selectionStart,4);assert.equal(field.selectionEnd,4);
  field.fire("compositionend");assert.equal(field.value,text);assert.deepEqual(history,[text,composed]);
  assert.equal(seen.filter(message=>message.type==="reconcile").length,1);stop();
});
test("malformed and failed rewind responses complete once as failure and never navigate or retry",async()=>{
  for(const outcome of ["missing","null","number","object","refused","rejected","uncertain"]) {
    const seen=[];let emitted=false;let sends=0;
    const core={step:message=>{seen.push(message);const p=packet();if(message.type==="act"&&!emitted){emitted=true;p.commands=[{type:"command",id:29,command:{name:"rewind",arg:"1"},incarnation:"owner",run:null,seen:19}];}return p;},dispose(){}};
    const h=harness(core);h.options.window={location:{reload:()=>assert.fail("rewind must not reload"),assign:()=>assert.fail("rewind must not navigate")}};
    h.wire.prompt=async()=>{
      sends++;
      if(outcome==="rejected"||outcome==="uncertain")throw Object.assign(new Error("RewindFailed"),{uncertain:outcome==="uncertain"});
      const answer={ok:true,reload:true,navigate:"/s/unwanted/"};
      if(outcome==="null")answer.rewound=null;
      if(outcome==="number")answer.rewound=17;
      if(outcome==="object")answer.rewound={text:"private"};
      if(outcome==="refused"){answer.ok=false;answer.rewound="must not be restored";}
      return answer;
    };
    const stop=await start(h.options);h.flush();find(h.root,node=>node.className==="lh-send").fire("click");
    await new Promise(resolve=>setImmediate(resolve));
    const finished=seen.filter(message=>message.type==="done"||message.type==="failed");
    assert.deepEqual(finished,[{type:"failed",id:29,error:outcome==="rejected"||outcome==="uncertain"?"RewindFailed":"InvalidRewindReply",uncertain:outcome!=="rejected"}]);
    assert.equal(sends,1);stop();
  }
});
test("a disposed requester cannot apply a late private rewind result",async()=>{
  const seen=[];let emitted=false;let resolve;let disposed=0;
  const core={step:message=>{seen.push(message);const p=packet();if(message.type==="act"&&!emitted){emitted=true;p.commands=[{type:"command",id:31,command:{name:"rewind",arg:"1"},incarnation:"owner",run:null,seen:19}];}return p;},dispose(){disposed++;}};
  const h=harness(core);h.wire.prompt=()=>new Promise(done=>{resolve=done;});
  const stop=await start(h.options);h.flush();find(h.root,node=>node.className==="lh-send").fire("click");stop();
  const before=seen.length;resolve({ok:true,rewound:"late private\nall lines"});await new Promise(done=>setImmediate(done));
  assert.equal(seen.length,before);assert.equal(disposed,1);
  assert.equal(seen.some(message=>message.type==="done"||message.type==="failed"),false);
});

test("semantic scroll moves the DOM viewport, never a duplicated key map",async()=>{
  let issued=false;
  const core={step:message=>{const p=packet();if(message.type==="act"&&!issued){issued=true;p.commands=[{type:"scroll",back:true}];}return p;},dispose(){}};
  const h=harness(core);const stop=await start(h.options);h.flush();
  const viewport=find(h.root,node=>node.className==="lh-transcript");
  viewport.clientHeight=200;viewport.scrollHeight=2000;viewport.scrollTop=1000;
  find(h.root,node=>node.className==="lh-send").fire("click");
  assert.equal(viewport.scrollTop,900);stop();
});
test("hidden desktop attention uses existing permission and never asks for it",async()=>{
  for(const visibility of ["visible","hidden"])for(const permission of ["granted","default","denied"]) {
    const notices=[];
    class Notification {static permission=permission;static requestPermission(){throw new Error("must not prompt");}constructor(title,body){notices.push({title,...body});}}
    const core={step:message=>{const p=packet();if(message.type==="authority")p.commands=[{type:"notify",title:"literal session",body:"turn completed"}];return p;},dispose(){}};
    const h=harness(core);h.options.Notification=Notification;h.document.visibilityState=visibility;
    const stop=await start(h.options);h.listener.onEvent({type:"literal"});
    assert.equal(notices.length,visibility==="hidden"&&permission==="granted"?1:0);
    if(notices.length)assert.deepEqual(notices[0],{title:"literal session",body:"turn completed"});stop();
  }
});

test("queued completion forwards the accepted end and renders only core logical rows",async()=>{
  const seen=[];let issued=false;
  const receipt={input:11,client:"0000000000000001",id:201};
  const core={step:message=>{
    seen.push(message);const p=packet();
    if(message.type==="act"&&!issued){issued=true;p.commands=[{type:"submit",id:7,text:"private original\nwhole body",incarnation:"i",run:3,seen:19}];}
    if(message.type==="done"){
      p.doc.live=[{...row(0,"» private original …"),kind:"queued",ordinal:null}];p.ui.queued={count:1};
    }
    return p;
  },dispose(){}};
  const h=harness(core);h.wire.prompt=async()=>({ok:true,receipt,queued:true,log_end:9007199254740993n,seen:19});
  const stop=await start(h.options);h.flush();find(h.root,node=>node.className==="lh-send").fire("click");
  await new Promise(resolve=>setImmediate(resolve));h.flush();
  assert.deepEqual(seen.find(message=>message.type==="done"),{type:"done",id:7,reply:{type:"submitted",reply:{receipt,queued:true,log_end:9007199254740993n}}});
  assert.equal(h.root.textContent.split("» private original …").length-1,1);
  assert.equal(find(h.root,node=>node.className==="lh-queue"),null);
  stop();
});


test("the page leaves reconnect receipt refresh to transport and keeps resume/latest explicit", async () => {
  const streams=[];const listeners=new Map();let receipts=0;let prompts=0;
  const core={step:message=>{
    const p=packet([],{identity:{incarnation:"literal",run:null,seen:19}});p.doc.detached=true;
    if(message.type==="key")p.commands=[{type:"latest"}];return p;
  },dispose(){}};
  const h=harness(core);
  h.options.window={addEventListener:(name,fn)=>listeners.set(name,fn),removeEventListener:name=>listeners.delete(name)};
  h.wire.stream=async options=>{streams.push(options);};
  h.wire.receive=async()=>{receipts++;return "unexpected page-owned refresh";};
  h.wire.prompt=async()=>{prompts++;return {};};
  const stop=await start(h.options);
  try {
    h.flush();assert.equal(streams.length,1);assert.equal(receipts,0);
    const cursor=`${"a".repeat(43)}:19:0:0`;streams[0].onCursor(cursor);
    streams[0].onLost(500);await new Promise(resolve=>setImmediate(resolve));
    assert.equal(streams.length,1,"loss did not replace the backoff owner");assert.equal(streams[0].signal.aborted,false);assert.equal(receipts,0);
    listeners.get("pagehide")();assert.equal(streams[0].signal.aborted,true);
    listeners.get("pageshow")({persisted:true});assert.equal(streams.length,2);assert.equal(streams[1].from,cursor);
    find(h.root,node=>node.tagName==="textarea").fire("keydown",{key:"Escape"});
    assert.equal(streams.length,3);assert.equal(streams[1].signal.aborted,true);assert.equal(streams[2].from,"0","explicit Latest reseeds");
    assert.equal(receipts,0);assert.equal(prompts,0);
  } finally {stop();}
  assert.equal(streams[2].signal.aborted,true);assert.equal(listeners.size,0);
});

test("a refused read of every fenced kind reaches the core as an answer, never as a page failure",async()=>{
  // A refusal is the owner naming the window that supersedes this one: the
  // page hands it to the core, which reseeds. Nothing of it is a failure.
  const stale={kind:"stale",value:{incarnation:"owner",end:19,records:2,total_records:2,first:0,revision:[0,3]}};
  const reads={
    record:{kind:"record",revision:[0,1],index:0,offset:0},
    before:{kind:"before",revision:[0,1],index:3},
    after:{kind:"after",revision:[0,1],index:3},
    frame:{kind:"frame",revision:[0,1]},
    message:{kind:"message",revision:[0,1],index:2,offset:0},
    prompts:{kind:"prompts",revision:[0,1],total:2,before:2},
  };
  for(const [kind,read] of Object.entries(reads)) {
    const seen=[];const posts=[];let issued=false;
    const core={step:message=>{
      seen.push(message);const p=packet();
      if(message.type==="tick"&&!issued){issued=true;p.commands=[{type:"read",serial:11,read}];}
      return p;
    },dispose(){}};
    const h=harness(core);
    h.wire.request=async(url,options)=>{
      if(!url.endsWith("/read"))return {ok:true,text:async()=>"{}"};
      assert.equal(url,"/s/literal/read");posts.push(JSON.parse(options.body));
      return {ok:true,text:async()=>JSON.stringify(stale)};
    };
    const stop=await start(h.options);h.flush();
    await new Promise(done=>setImmediate(done));
    assert.deepEqual(posts,[read],`${kind} posts the read it was given`);
    assert.deepEqual(seen.filter(message=>message.type==="read"),[{type:"read",serial:11,reply:stale}],`${kind} answers the core`);
    assert.equal(seen.some(message=>message.type==="read_failed"||message.type==="failed"),false,`${kind} is not a failure`);
    stop();
  }
});

test("startup abort and pagehide cancel initialization before a guest is owned",async()=>{
  for(const trigger of ["abort","pagehide"]){
    const h=page();
    const clock=new Clock();
    const control=new AbortController();
    const listeners=new Map();
    let requested;
    const starting=start({
      ...h,
      clock,
      signal:control.signal,
      location:{pathname:"/s/literal/"},
      document:{...h.document,querySelector:selector=>selector==='meta[name="lh-access"]'?{getAttribute:()=>"proxy"}:h.document.querySelector(selector)},
      window:{addEventListener:(name,handler)=>listeners.set(name,handler),removeEventListener:name=>listeners.delete(name)},
      fetch:async(_path,options)=>{requested=options.signal;return new Promise(()=>{});},
    });
    await new Promise(resolve=>setImmediate(resolve));
    if(trigger==="abort")control.abort();
    else listeners.get("pagehide")();
    const stop=await starting;
    stop();
    assert.equal(requested.aborted,true);
    assert.equal(clock.timers.size,0);
    assert.equal(listeners.size,0);
    assert.equal(h.document.listeners.size,0);
  }
});

test("startup deadline renders a credential-free recovery action",async()=>{
  const h=page();
  const clock=new Clock();
  const starting=start({
    ...h,clock,
    location:{pathname:"/s/literal/"},
    document:{...h.document,querySelector:selector=>selector==='meta[name="lh-access"]'?{getAttribute:()=>"proxy"}:h.document.querySelector(selector)},
    fetch:async()=>new Promise(()=>{}),
  });
  await new Promise(resolve=>setImmediate(resolve));
  clock.tick(30_000);
  const stop=await starting;
  assert.match(h.root.textContent,/did not respond in time/);
  assert.match(h.root.textContent,/reload/);
  assert.equal(clock.timers.size,0);
  stop();
});

test("pause and disposal cancel ticks, frame callbacks, inputs and stale stream publication",async()=>{
  const seen=[];
  let disposed=0;
  let cancelled=0;
  let closed=0;
  const listeners=new Map();
  const core={step:message=>{seen.push(message);return packet([],{turn:{busy:true}});},dispose(){disposed++;}};
  const h=harness(core);
  h.wire.cancel=()=>{cancelled++;};
  h.wire.dispose=()=>{closed++;};
  h.options.window={addEventListener:(name,handler)=>listeners.set(name,handler),removeEventListener:name=>listeners.delete(name)};
  const stop=await start(h.options);
  const clock=h.options.clock;
  const old=h.listener;
  assert.equal(clock.timers.size,1);
  clock.tick(99);
  assert.equal(seen.filter(message=>message.type==="tick").length,1);
  clock.tick(1);
  assert.equal(seen.filter(message=>message.type==="tick").length,2);
  listeners.get("pagehide")();
  assert.equal(cancelled,1);
  assert.equal(clock.timers.size,0);
  listeners.get("pageshow")({persisted:true});
  const before=seen.length;
  old.onEvent({type:"obsolete"});old.onCursor("obsolete");old.onLost(500);old.onRefused("Unauthorized");
  assert.equal(seen.length,before);
  const field=find(h.root,node=>node.tagName==="textarea");
  stop();stop();
  h.flush();
  field.fire("input");field.fire("keydown",{key:"Enter"});
  clock.tick(10_000);
  assert.equal(seen.length,before);
  assert.equal(disposed,1);assert.equal(closed,1);
  assert.equal(clock.timers.size,0);assert.equal(listeners.size,0);
  assert.equal(h.document.listeners.size,0);assert.equal(field.listeners.size,0);
});

test("boot targets bound navigation length and preserve only an exact capability",()=>{
  const document=id=>({querySelector:()=>({getAttribute:()=>id})});
  const capability="a".repeat(43);
  assert.equal(target({hash:`#cap=${capability}`},document("a".repeat(2036))).length,2096);
  assert.equal(target({},document("a".repeat(2037))),null);
  assert.equal(target({hash:`#cap=${capability}extra`},document("id")),"/s/id/app.html");
  let navigated;
  assert.equal(hop({replace:path=>{navigated=path;}},document("id")),true);
  assert.equal(navigated,"/s/id/app.html");
});

test("download URLs are bounded, expire on virtual time and are revoked on disposal",async t=>{
  const made=[];
  const revoked=[];
  t.mock.method(URL,"createObjectURL",()=>{const url=`blob:fixture-${made.length}`;made.push(url);return url;});
  t.mock.method(URL,"revokeObjectURL",url=>revoked.push(url));
  const core={step:()=>packet([{id:1,kind:"call",status:"done",artifact:"0",runs:[],links:[]}]),dispose(){}};
  const h=harness(core);
  h.wire.request=async path=>path.endsWith("/ui")?{ok:true,text:async()=>"{}"}:{ok:true,blob:async()=>new Blob(["output"])};
  const stop=await start(h.options);h.flush();
  const save=find(h.root,node=>node.tagName==="button"&&node.textContent==="save");
  for(let i=0;i<9;i++)await save.fire("click");
  const clock=h.options.clock;
  assert.equal(made.length,9);assert.deepEqual(revoked,[made[0]]);assert.equal(clock.timers.size,8);
  clock.tick(29_999);assert.equal(revoked.length,1);
  clock.tick(1);assert.equal(revoked.length,9);assert.equal(clock.timers.size,0);
  await save.fire("click");assert.equal(clock.timers.size,1);
  stop();assert.equal(revoked.length,10);assert.equal(clock.timers.size,0);
});

test("late download and clipboard completions cannot affect a disposed page",async()=>{
  for(const kind of ["download","clipboard"]){
    let release;
    let created=0;
    const core={step:()=>packet([{id:1,kind:"call",status:"done",artifact:"0",runs:[{s:"plain",t:"output"}],links:[]}]),dispose(){}};
    const h=harness(core);
    h.options.clipboard={writeText:()=>new Promise(resolve=>{release=resolve;})};
    h.wire.request=async path=>path.endsWith("/ui")?{ok:true,text:async()=>"{}"}:new Promise(resolve=>{
      release=()=>resolve({ok:true,blob:async()=>{created++;return new Blob(["output"]);}});
    });
    const stop=await start(h.options);h.flush();
    const button=find(h.root,node=>node.tagName==="button"&&node.textContent===(kind==="download"?"save":"copy"));
    const clicking=button.fire("click");
    stop();release();await clicking;
    assert.equal(h.options.clock.timers.size,0);
    assert.equal(created,kind==="download"?1:0);
    assert.doesNotMatch(h.root.textContent,/copied/);
  }
});

test("missing clipboard reports failure instead of announcing a copy",async()=>{
  const core={step:()=>packet([{id:1,kind:"call",status:"done",runs:[{s:"plain",t:"output"}],links:[]}]),dispose(){}};
  const h=harness(core);h.options.clipboard={};
  const stop=await start(h.options);h.flush();
  await find(h.root,node=>node.tagName==="button"&&node.textContent==="copy").fire("click");
  h.flush();assert.match(h.root.textContent,/copy failed/);assert.doesNotMatch(h.root.textContent,/copied/);stop();
});
