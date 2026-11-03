// Actual-module acceptance. Expected values are literals, not a second reducer.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { ABI_VERSION, Guest, SCHEMA, load } from "./lh.mjs";
import { Assembly, parse, stringify } from "./json.mjs";
const artifact=process.env.LH_WASM;
if(!artifact)throw new Error("LH_WASM must name the built lh_wasm.wasm");
const module=await WebAssembly.compile(await readFile(artifact));
async function guest(env={}) {return Guest.create((await WebAssembly.instantiate(module,{})).exports,env);}
const authority=(core,event)=>core.step({type:"authority",event});
const snapshot=(overrides={})=>({type:"snapshot",incarnation:"inc-7",run:null,seen:0,busy:false,cursor:{log:0,live:0},...overrides});
const recorded=(at,role,content)=>({type:"recorded",at,record:{type:"message",message:{role,content}}});
const edit=(core,text,start=0,end=start)=>core.step({type:"edit",start,end,text});
const press=(core,code,at_ms=5000,cursor=0)=>core.step({type:"key",key:{code},cursor,at_ms});
const words=doc=>doc.rows.flatMap(row=>row.runs.map(run=>run.t)).join("\n");
const returned=(input,text,sequence=9)=>({receipt:{input,client:"literal-origin",id:input+1},text,fenced:false,sequence});
const delivery=(entries)=>({type:"delivery",incarnation:"inc-7",recipient:"literal-recipient",generation:9,entries});

test("exact six-export ABI has no dispatch, polls or packed-frame contract",async()=>{
  const core=await guest();try {
    assert.equal(ABI_VERSION,3);assert.equal(core.exports.lh_abi_version(),3);
    assert.throws(()=>Guest.create({lh_abi_version:()=>2}),/ABI version/);
    assert.deepEqual(Object.keys(core.exports).filter(name=>name.startsWith("lh_")).sort(),["lh_abi_version","lh_alloc","lh_dealloc","lh_dispose","lh_new","lh_step"]);
    const packet=core.step({type:"tick",now_ms:0});assert.deepEqual(Object.keys(packet).sort(),["commands","doc","ui"]);
    assert.equal(packet.doc.schema,SCHEMA);assert.equal(packet.ui.schema,2);assert.equal(packet.ui.prompt.limit,262144);
    assert.equal(packet.ui.labels.copy,"copy");assert.equal(packet.ui.session.program,"lh");
  }finally{core.dispose();}
});
test("literal transcript rows arrive once, no Scene; unchanged and resize packets do not resend",async()=>{
  const core=await guest();try {
    authority(core,snapshot());const user=authority(core,recorded(1,"user","hello"));
    assert.equal(user.doc.rows[0].kind,"user");assert.equal(user.doc.rows[0].runs[0].s,"user");assert.equal(words(user.doc),"hello");
    const reply=authority(core,recorded(2,"assistant","**hi**"));assert.match(words(reply.doc),/hi/);
    assert.equal(reply.doc.gen,user.doc.gen);assert.equal(reply.ui.identity.seen,2);
    const quiet=core.step({type:"tick",now_ms:9});assert.deepEqual(quiet.doc.rows,[]);assert.equal(quiet.doc.first_changed,null);assert.equal(quiet.doc.live,null);
    const resize=core.step({type:"resize",width:12,height:4});assert.deepEqual(resize.doc.rows,[]);assert.equal(resize.doc.gen,user.doc.gen);
    const reset=authority(core,{type:"reset",snapshot:snapshot({incarnation:"inc-9",seen:40})});assert.ok(reset.doc.gen>quiet.doc.gen);assert.doesNotMatch(words(reset.doc),/hello/);assert.equal(reset.ui.identity.seen,40);
  }finally{core.dispose();}
});
test("one step emits one correlated effect and unknown/wrong-kind/duplicate completion is inert",async()=>{
  const core=await guest();try {
    authority(core,snapshot({run:4,seen:12}));edit(core,"hello");
    const sent=press(core,"enter");assert.deepEqual(sent.commands,[{type:"submit",id:1,text:"hello",incarnation:"inc-7",run:4,seen:12}]);assert.equal(sent.ui.prompt.text,"");
    edit(core,"new typing");core.step({type:"done",id:1,reply:{type:"answered",reply:true}});
    core.step({type:"failed",id:999,error:"Network",uncertain:false});
    const uncertain=core.step({type:"failed",id:1,error:"Network",uncertain:true});assert.equal(uncertain.ui.message,"may have been sent; waiting for authority");assert.equal(uncertain.ui.prompt.changed,false);
    const duplicate=core.step({type:"failed",id:1,error:"duplicate",uncertain:false});assert.equal(duplicate.ui.prompt.changed,false);assert.deepEqual(duplicate.commands,[]);
    core.step({type:"reset"});const stale=core.step({type:"done",id:1,reply:{type:"ok"}});assert.deepEqual(stale.commands,[]);
  }finally{core.dispose();}
});
test("approval target is incarnation/run/question and survives POST success until exact Resolved",async()=>{
  const core=await guest();try {
    authority(core,snapshot({run:4}));authority(core,{type:"approval",incarnation:"inc-7",run:4,id:9,tool_call_id:"call",call:"printf literal",why:"ask",child:null});
    const ready=core.step({type:"tick",now_ms:1000});const action=ready.ui.approval.choices[0].action;
    assert.deepEqual(action,{type:"answer",incarnation:"inc-7",run:4,id:9,choice:"allow_once"});
    assert.deepEqual(core.step({type:"act",action}).commands,[],"folding a question is not painted consent");
    const stale=core.step({type:"act",action:{...action,run:5}});assert.deepEqual(stale.commands,[]);
    assert.ok(ready.ui.presentation,"the fixture must explicitly present the exact question");
    core.step({type:"presented",presentation:ready.ui.presentation});
    const sent=core.step({type:"act",action});assert.deepEqual(sent.commands,[{type:"answer",id:1,incarnation:"inc-7",run:4,question:9,choice:"allow_once"}]);assert.equal(sent.ui.approval.stale,true);
    assert.deepEqual(core.step({type:"act",action}).commands,[]);
    assert.ok(core.step({type:"done",id:1,reply:{type:"answered",reply:true}}).ui.approval);
    assert.ok(authority(core,{type:"resolved",incarnation:"inc-7",run:5,id:9}).ui.approval);
    assert.equal(authority(core,{type:"resolved",incarnation:"inc-7",run:4,id:9}).ui.approval,null);
  }finally{core.dispose();}
});
test("configured keys, empty bindings and semantic Send use the common router",async()=>{
  const core=await guest({settings:{keys:{"enter":[],"alt+x":["prompt.send"]}}});try {
    authority(core,snapshot());edit(core,"literal");assert.deepEqual(press(core,"enter").commands,[]);
    const sent=core.step({type:"key",key:{code:{char:"x"},alt:true},cursor:7,at_ms:1});assert.equal(sent.commands[0].text,"\nliteral");
    edit(core,"button draft");const button=core.step({type:"act",action:{type:"send"}});assert.equal(button.commands[0].text,"button draft");
    edit(core,"/help");const help=core.step({type:"act",action:{type:"send"}});assert.deepEqual(help.commands,[]);assert.match(words(help.doc),/alt\+x/);assert.doesNotMatch(words(help.doc),/ctrl\+p/);
  }finally{core.dispose();}
});
test("lost application ACK repeats proof but not recovery; equal text with distinct receipts remains distinct",async()=>{
  const core=await guest();try {
    authority(core,snapshot());edit(core,"new draft");
    const event=delivery([returned(0,"original\ncomplete"),returned(1,"original\ncomplete")]);
    const first=authority(core,event);assert.deepEqual(first.ui.delivery_ack,{incarnation:"inc-7",recipient:"literal-recipient",generation:9});assert.equal(first.ui.prompt.changed,false,"new draft/caret not replaced");
    const duplicate=authority(core,event);assert.deepEqual(duplicate.ui.delivery_ack,first.ui.delivery_ack);assert.deepEqual(duplicate.doc.rows,[]);
    assert.equal(press(core,"up").ui.prompt.text,"original\ncomplete");
    // Equal text/caret needs no repeated textarea patch. Two distinct history
    // positions are proved by the Down sequence, not by echoing unchanged text.
    const older=press(core,"up");assert.equal(older.ui.prompt.changed,false);assert.equal(older.ui.prompt.text,null);
    const newer=press(core,"down",5000,17);assert.equal(newer.ui.prompt.changed,false);assert.equal(newer.ui.prompt.text,null);
    assert.equal(press(core,"down",5000,17).ui.prompt.text,"new draft","distinct receipts require two Down steps; repeated ACK offers add none");
    const wrong=authority(core,{...event,incarnation:"stale"});assert.equal(wrong.ui.delivery_ack,null);
  }finally{core.dispose();}
});
test("actual authority and command identities retain all u64 bits",async()=>{
  const core=await guest();try {
    authority(core,snapshot({run:9007199254740993n,seen:18446744073709551614n}));edit(core,"wide identity");
    const packet=press(core,"enter");assert.equal(packet.ui.identity.seen,18446744073709551614n);assert.equal(packet.commands[0].run,9007199254740993n);assert.equal(packet.commands[0].seen,18446744073709551614n);
  }finally{core.dispose();}
});
test("UTF-8 edits, invalid boundaries, unknown messages and UTF-8 decode leave the instance usable",async()=>{
  const core=await guest();try {
    edit(core,"é中");const refused=edit(core,"x",1,2);
    // A rejected textarea edit must send the authoritative text/caret back.
    assert.equal(refused.ui.prompt.changed,true);assert.equal(refused.ui.prompt.text,"é中");assert.equal(refused.ui.prompt.cursor,5);assert.match(refused.ui.message,/InvalidEdit/);
    assert.equal(edit(core,"bye",0,5).ui.prompt.cursor,3);
    assert.throws(()=>core.step({type:"from_a_newer_loader"}),/refused/);assert.throws(()=>core.step({type:"tick",now_ms:"later"}),/refused/);
    assert.deepEqual(authority(core,{type:"from_a_newer_authority"}).commands,[]);
    const e=core.exports;const ptr=e.lh_alloc(1);new Uint8Array(e.memory.buffer,ptr,1)[0]=255;assert.equal(e.lh_step(core.id,ptr,1,core.out),0);e.lh_dealloc(ptr,1);
    assert.equal(core.step({type:"tick",now_ms:0}).ui.prompt.changed,false);
  }finally{core.dispose();}
});
test("normalized textarea edits return one canonical patch and preserve following UTF-8 edits",async()=>{
  const core=await guest();try {
    authority(core,{type:"control",incarnation:"inc-7",run:null,seen:0});
    const plain=edit(core,"AB");assert.equal(plain.ui.prompt.changed,false);assert.equal(plain.ui.prompt.text,null);
    const normalized=edit(core,"x\u0007y",2);assert.equal(normalized.ui.prompt.changed,true);assert.equal(normalized.ui.prompt.text,"ABxy");assert.equal(normalized.ui.prompt.cursor,4);
    assert.equal(core.step({type:"tick",now_ms:0}).ui.prompt.changed,false);
    assert.equal(edit(core,"Q",4).ui.prompt.changed,false,"verbatim typing keeps the no-echo path");
    const unicode=edit(core,"é\u0085中",2,4);assert.equal(unicode.ui.prompt.text,"ABé中Q");assert.equal(unicode.ui.prompt.cursor,7);
    const astral=edit(core,"🙂",7);assert.equal(astral.ui.prompt.changed,false);assert.equal(astral.ui.prompt.cursor,11);
    const stripped=edit(core,"\u0007",11);assert.equal(stripped.ui.prompt.changed,true);assert.equal(stripped.ui.prompt.text,"ABé中🙂Q");assert.equal(stripped.ui.prompt.cursor,11);
    assert.equal(edit(core,"",7,11).ui.prompt.changed,false);
    const sent=core.step({type:"act",action:{type:"send"}});assert.equal(sent.commands[0].text,"ABé中Q");
  }finally{core.dispose();}
});
test("a stripped insertion syncs the clicked caret before following UTF-8 typing and submission",async()=>{
  const core=await guest();try {
    authority(core,{type:"control",incarnation:"inc-7",run:null,seen:0});
    assert.equal(edit(core,"é中").ui.prompt.cursor,5);
    const stripped=edit(core,"\u0007",2);
    assert.equal(stripped.ui.prompt.changed,true);assert.equal(stripped.ui.prompt.text,"é中");assert.equal(stripped.ui.prompt.cursor,2);
    assert.equal(core.step({type:"tick",now_ms:0}).ui.prompt.changed,false);
    const typed=edit(core,"🙂",stripped.ui.prompt.cursor);
    assert.equal(typed.ui.prompt.changed,false);assert.equal(typed.ui.prompt.cursor,6);
    const sent=core.step({type:"act",action:{type:"send"}});assert.equal(sent.commands[0].text,"é🙂中");
  }finally{core.dispose();}
});
test("actual module refuses foreign/overflow ranges, wrong frees and stale or double-closed handles",async()=>{
  const e=(await WebAssembly.instantiate(module,{})).exports;const id=e.lh_new(0,0);const input=e.lh_alloc(128);const out=e.lh_alloc(8);
  try {
    const bytes=new TextEncoder().encode('{"type":"edit","start":0,"end":0,"text":"kept"}');new Uint8Array(e.memory.buffer,input,bytes.length).set(bytes);
    for(const [ptr,len,dst] of [[1,4,out],[input,0xfffffff0,out],[input+127,2,out],[input,bytes.length,1],[0xfffffff0,64,out]])assert.equal(e.lh_step(id,ptr,len,dst),0);
    assert.notEqual(e.lh_dealloc(input,127),0);assert.notEqual(e.lh_dealloc(input+1,127),0);assert.notEqual(e.lh_step(id,input,bytes.length,out),0);
    assert.equal(e.lh_dispose(id),0);assert.notEqual(e.lh_dispose(id),0);assert.equal(e.lh_step(id,0,0,out),0);
    const replacement=e.lh_new(0,0);assert.notEqual(replacement,id);assert.equal(e.lh_step(id,input,bytes.length,out),0);assert.equal(e.lh_dispose(replacement),0);
  }finally{e.lh_dealloc(input,128);e.lh_dealloc(out,8);e.lh_dispose(id);}
});
test("sixteen slots, generation reuse and owned labels do not exhaust lifetime capacity",async()=>{
  const e=(await WebAssembly.instantiate(module,{})).exports;const ids=Array.from({length:16},()=>e.lh_new(0,0));assert.deepEqual(ids,Array.from({length:16},(_,i)=>16+i));assert.equal(e.lh_new(0,0),0);for(const id of ids)assert.equal(e.lh_dispose(id),0);
  for(let i=0;i<1000;i++){const core=Guest.create(e,{program:{name:`label${i}`}});try{assert.equal(core.step({type:"tick",now_ms:0}).ui.session.program,`label${i}`);}finally{core.dispose();}}
  assert.throws(()=>Guest.create(e,{program:{name:"é".repeat(129)}}),/environment/);
});
test("multi-chunk escaped command drains once; new input cannot interrupt its continuation",async()=>{
  const core=await guest();try {
    const text='é中\\"'.repeat(30000);edit(core,text);
    let calls=0;const step=core.exports.lh_step.bind(core.exports);
    // A facade counts real ABI calls without replacing their behavior.
    const exports={...core.exports,lh_step:(...args)=>{calls++;return step(...args);}};core.exports=exports;
    const packet=core.step({type:"act",action:{type:"send"}});assert.ok(calls>1);assert.equal(packet.commands.length,1);assert.equal(packet.commands[0].text,text);assert.equal(packet.commands[0].id,1);
    assert.equal(core.step({type:"tick",now_ms:0}).commands.length,0);
  }finally{core.dispose();}
});
test("lossless JSON survives split UTF-8, escapes, wide IDs and adversarial object keys",()=>{
  const text='{"id":18446744073709551615,"s":"é中\\n\\u0000","__proto__":{"safe":1}}';const encoded=new TextEncoder().encode(text);const parser=new Assembly({bytes:encoded.length,parts:encoded.length});for(const byte of encoded)parser.push(new Uint8Array([byte]));
  const value=parser.finish();assert.equal(value.id,18446744073709551615n);assert.equal(value.s,"é中\n\0");assert.equal(Object.getPrototypeOf(value),Object.prototype);assert.equal(value.__proto__.safe,1);
  assert.equal(parse(stringify(value)).id,value.id);for(const invalid of ['[1,]','{"a":1,}','01','true false','"\\x"'])assert.throws(()=>parse(invalid));
});
test("load accepts bytes/module and disposal is idempotent",async()=>{
  for(const source of [await readFile(artifact),module]){const core=await load(source);assert.equal(core.step({type:"tick",now_ms:0}).ui.schema,2);core.dispose();core.dispose();assert.throws(()=>core.step({type:"tick",now_ms:0}),/disposed/);}
});

test("Response loading selects native streaming by MIME and preserves byte fallback",async()=>{
  const bytes=await readFile(artifact);
  const streaming=WebAssembly.instantiateStreaming;
  let calls=0;
  const selected=(...args)=>{calls++;return streaming(...args);};
  const check=async source=>{
    const core=await load(source);
    try {assert.equal(core.step({type:"tick",now_ms:0}).ui.schema,2);}
    finally {core.dispose();}
  };
  try {
    WebAssembly.instantiateStreaming=selected;
    await check(new Response(bytes,{headers:{"content-type":"application/wasm"}}));
    assert.equal(calls,1,"matching MIME uses the real native streaming compiler");
    let fallback=0;
    const response=new Response(bytes,{headers:{"content-type":"application/octet-stream"}});
    const arrayBuffer=response.arrayBuffer.bind(response);
    response.arrayBuffer=()=>{fallback++;return arrayBuffer();};
    await check(response);
    assert.equal(calls,1);assert.equal(fallback,1,"other MIME uses response bytes");
    WebAssembly.instantiateStreaming=undefined;
    await check(new Response(bytes,{headers:{"content-type":"application/wasm"}}));
    assert.equal(calls,1,"missing streaming API retains the byte path");
    WebAssembly.instantiateStreaming=selected;
    await assert.rejects(load(new Response(new Uint8Array([0]),{
      headers:{"content-type":"application/wasm"},
    })),WebAssembly.CompileError);
    assert.equal(calls,2,"invalid streaming modules are refused, not retried");
  } finally {WebAssembly.instantiateStreaming=streaming;}
});

// Native JSON is the oracle, including syntax rejection and finite assembly.
test("native JSON retains decimal identities without interpreting strings",()=>{
  const value=parse('{"id":18446744073709551615,"negative":-9007199254740993,"cost":1.25,"text":"$lhInteger$0"}');
  assert.equal(value.id,18446744073709551615n);assert.equal(value.negative,-9007199254740993n);
  assert.equal(value.cost,1.25);assert.equal(parse(stringify(value)).text,"$lhInteger$0");
  for(const invalid of ['{"x":1,}', '[1,]', '{"x":01}', 'true false'])assert.throws(()=>parse(invalid),SyntaxError);
  const short=new Assembly({bytes:1,parts:1});assert.throws(()=>short.push(new Uint8Array([49,50])),RangeError);
  const one=new Assembly({bytes:2,parts:1});one.push(new Uint8Array([49]));assert.throws(()=>one.push(new Uint8Array([50])),RangeError);
});


test("compact projection strings preserve split UTF-8 and reject malformed or legacy wire atomically",async()=>{
  const core=await guest();try {
    const total={prompt:0,completion:0,cached:0,cache_write:0,cache_write_1h:0,reasoning:0,last:null,
      complete:true,cost_usd:0,priced:false,estimated:false,unpriced:false,
      encode:{tokens:0,ms:0,measured:false},decode:{tokens:0,ms:0,measured:false}};
    const head={end:9007199254740993n,open:false,usage:total,warming:total,warm_requests:0,
      first:31,records:32,total_records:32,revision:[5,8]};
    authority(core,snapshot({head}));
    // Node's standard codec encodes an independent literal record. Both cuts
    // fall inside code points, never at a repaired UTF-8 or JSON seam.
    const raw=Buffer.from('{"type":"message","message":{"role":"assistant","content":"é🙂"}}');
    const cuts=[raw.indexOf(0xc3)+1,raw.indexOf(0xf0)+2,raw.length];
    let offset=0;
    for(const end of cuts) {
      const fragment={revision:[5,8],index:31,source:{start:19,end:head.end,slot:7},offset,
        bytes:raw.subarray(offset,end).toString("base64url"),next:end<raw.length?end:null};
      for(const bytes of [[],Array.from(raw.subarray(offset,end)),"AB","AAB","Zg==","AA+_","é","A".repeat(87383)]) {
        // AuthorityEvent intentionally preserves undecodable events as Unknown.
        // They must be inert, not consume this seed's valid next seam.
        const ignored=authority(core,{type:"projection",fragment:{...fragment,bytes}});
        assert.deepEqual(ignored.doc.rows,[]);assert.deepEqual(ignored.commands,[]);
        assert.equal(ignored.ui.identity.seen,0);
        // Direct typed fragment messages have no Unknown fallback: malformed
        // strings and legacy arrays must be refused before folding any state.
        assert.throws(()=>core.step({type:"read",serial:1,reply:{kind:"fragment",value:{...fragment,bytes}}}),/refused/);
      }
      const packet=authority(core,{type:"projection",fragment});
      if(end<raw.length) {
        assert.deepEqual(packet.doc.rows,[],"an incomplete record publishes no rows");
        assert.equal(packet.ui.identity.seen,0,"an incomplete seed does not publish its captured end");
      } else {
        assert.equal(packet.doc.rows.filter(row=>row.kind==="paragraph").flatMap(row=>row.runs.map(run=>run.t)).join(""),"é🙂");
        assert.equal(packet.ui.identity.seen,9007199254740993n);
        assert.equal(packet.doc.schema,2);assert.equal(packet.ui.schema,2);
      }
      offset=end;
    }
    assert.deepEqual(core.step({type:"tick",now_ms:1}).doc.rows,[],"completed rows are not replayed");
  }finally{core.dispose();}
});
