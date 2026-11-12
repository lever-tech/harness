// One portable View: synchronously fold every message, paint at most once per RAF.
import { Transcript, href } from "./document.mjs";
import { Composer, keyboard, bytesOf } from "./composer.mjs";
import { load } from "./lh.mjs";
import { parse, stringify } from "./json.mjs";
import * as transport from "./transport.mjs";
export const SESSION_PAGE = /^\/s\/(?:[A-Za-z0-9_-][A-Za-z0-9_.-]*\/)*[A-Za-z0-9_-][A-Za-z0-9_.-]*\/?$/;
export function target(answer) {
  if(answer?.reload===true)return {reload:true};
  const navigate=typeof answer?.navigate==="string"?answer.navigate:"";
  return SESSION_PAGE.test(navigate)&&!/\/app\.html\/?$/.test(navigate)?{navigate}:null;
}
const classOf=name=>`lh-${String(name??"plain").replace(/[^a-z_]/g,"")}`;
const keyName=key=>stringify([key.code,Boolean(key.control),Boolean(key.alt),Boolean(key.shift)]);
// Canonical unpadded base64 carries floor(length * 3 / 4) decoded bytes.
const fragmentBytes=part=>Math.floor(part.bytes.length*3/4);
export async function start(options={}) {
  const document=options.document??globalThis.document;
  const win=options.window??globalThis.window;
  let wire=options.wire;
  const clock=options.clock??transport.clock;
  const cleanups=[];
  const delays=new Map();
  const downloads=new Map();
  const listen=(node,name,handler)=>{
    node?.addEventListener?.(name,handler);
    cleanups.push(()=>node?.removeEventListener?.(name,handler));
  };
  const fetch=options.fetch??globalThis.fetch;
  const meta=name=>document.querySelector?.(`meta[name="${name}"]`)?.getAttribute?.("content")??"";
  const root=options.root??document.querySelector?.("#lh")??document.body;
  const page=shell(document,root);
  const raf=options.requestAnimationFrame??win?.requestAnimationFrame?.bind(win)??(fn=>clock.setTimeout(fn,16));
  const cancelRaf=options.cancelAnimationFrame??win?.cancelAnimationFrame?.bind(win)??clock.clearTimeout;
  let base,guest,transcript,composer,ui=null,displayed=null;
  let stopped=false,paused=false,frame=null,timer=null,controller=null,cursor="0";
  let older=null,newer=null,detached=false,quantum=0;
  let pendingAnnouncement=null;
  let ackInFlight=null,acked=null;
  const announce=text=>{if(text)pendingAnnouncement=text;};
  const paint=()=>{
    if(stopped||paused||document.visibilityState==="hidden"||frame!==null)return;
    frame=raf(()=>{frame=null;if(stopped||paused)return;transcript.flush();const shown=ui;page.chrome(shown,act);displayed=shown;if(pendingAnnouncement){page.announce.textContent=pendingAnnouncement;pendingAnnouncement=null;}tell({type:"presented",presentation:page.pagerOpen?null:shown.presentation??null});});
  };
  const report=_error=>{if(guest&&!stopped&&!paused)tell({type:"host_error",error:"AdapterFailed"});};
  const act=action=>{if(!stopped&&!paused)tell({type:"act",action});};
  const tell=message=>{
    if(stopped||!guest)throw new Error("ViewClosed");
    const packet=guest.step(message); // Decode/fold failure propagates: the SSE cursor does not advance.
    transcript.accept(packet.doc);older=packet.doc.older;newer=packet.doc.newer;detached=packet.doc.detached;
    ui=packet.ui;transcript.labels=ui.labels;
    if(ui.prompt.changed)composer.sync(ui.prompt.text,ui.prompt.cursor);
    colors(document,ui.session.colors);document.title=ui.title;
    announce(ui.announce);if(message.type!=="presented")paint();
    maybeAck();
    if(ui.turn.busy&&timer===null&&!paused&&document.visibilityState!=="hidden")timer=clock.setTimeout(()=>{timer=null;tell({type:"tick",now_ms:clock.wall()});},100);
    if(!ui.turn.busy&&timer!==null){clock.clearTimeout(timer);timer=null;}
    for(const command of packet.commands)void run(command,guest).catch(report);
    return packet;
  };
  function maybeAck(){
    const ack=ui?.delivery_ack;
    if(!ack||!composer||composer.composing||ui.prompt.conflict||stopped)return;
    const key=stringify(ack);if(acked===key||ackInFlight===key)return;
    ackInFlight=key;
    void wire.acknowledge(ack).then(()=>{acked=key;}).catch(()=>{}).finally(()=>{if(ackInFlight===key)ackInFlight=null;});
  }
  const complete=(origin,id,reply)=>{if(!stopped&&origin===guest)tell({type:"done",id,reply});};
  const run=async(cmd,origin)=>{
    if(stopped)return;
    if(paused){
      if(cmd.type==="read")tell({type:"read_failed",serial:cmd.serial});
      else if(cmd.id!=null)tell({type:"failed",id:cmd.id,error:"RequestAborted",uncertain:false});
      return;
    }
    let answer=null;
    try {
      const observed={incarnation:cmd.incarnation,run:cmd.run??null,seen:cmd.seen};
      switch(cmd.type) {
        case "pager":
          tell({type:"unpresented"});await page.pager(cmd.text,ui.labels.transcript);complete(origin,cmd.id,{type:"ok"});paint();return;
        case "pick": {
          const response=await wire.request(`${base}/pick`,{method:"POST",headers:{"content-type":"application/json"},body:stringify({name:cmd.name,argument:cmd.argument})});
          if(!response.ok)throw Object.assign(new Error("ChoicesRefused"),{uncertain:false});
          complete(origin,cmd.id,{type:"choices",reply:parse(await response.text())});return;
        }
        case "submit": answer=await wire.prompt(cmd.text,observed);complete(origin,cmd.id,answer.receipt?{type:"submitted",reply:{receipt:answer.receipt,queued:answer.queued,log_end:answer.log_end}}:{type:"ok"});break;
        case "command":
          answer=await wire.prompt(`/${cmd.command.name}${cmd.command.arg?` ${cmd.command.arg}`:""}`,observed);
          // `/rewind`, and `/shell` alone, return text to the prompt.
          if(cmd.command.name==="rewind"||(cmd.command.name==="shell"&&!cmd.command.arg)) {
            if(answer?.ok!==true||typeof answer.rewound!=="string")throw new Error("InvalidRewindReply");
            complete(origin,cmd.id,{type:"rewound",reply:answer.rewound});return;
          }
          complete(origin,cmd.id,{type:"ok"});break;
        case "answer": answer=await wire.answer({incarnation:cmd.incarnation,run:cmd.run,id:cmd.question,choice:cmd.choice});complete(origin,cmd.id,{type:"answered",reply:answer.ok===true});break;
        case "cancel": answer=await wire.cancelRun({incarnation:cmd.incarnation,run:cmd.run});complete(origin,cmd.id,answer?.children?{type:"stopping",reply:answer.children}:{type:"ok"});break;
        case "send_now": await wire.sendNow({incarnation:cmd.incarnation,run:cmd.run});complete(origin,cmd.id,{type:"ok"});break;
        case "latest": follow();return;
        case "scroll":
          transcript.follow=false;
          page.transcript.scrollTop=Math.max(0,page.transcript.scrollTop+(cmd.back?-1:1)*page.transcript.clientHeight/2);
          transcript.follow=transcript.stuck();page.chipButton.hidden=transcript.follow;
          if(cmd.back&&page.transcript.scrollTop<48)backfill();
          else if(!cmd.back&&transcript.follow&&detached&&newer)backfill(true);
          return;
        case "notify": {
          const Notification=options.Notification??globalThis.Notification;
          if(document.visibilityState==="hidden"&&Notification?.permission==="granted")new Notification(cmd.title,{body:cmd.body});return;
        }
        case "read": {
          // A reset or reattach fences the answer; the core fences its seam.
          const generation=transcript.epoch,incarnation=ui.identity?.incarnation;
          const current=()=>!stopped&&!paused&&origin===guest&&transcript.epoch===generation&&ui.identity?.incarnation===incarnation;
          const failed=()=>{if(!stopped&&origin===guest)tell({type:"read_failed",serial:cmd.serial});};
          // Yield to the page after each 2MiB of decoded fragments.
          if(quantum>=2*1024*1024){quantum=0;await new Promise(resolve=>{
            const id=clock.setTimeout(()=>{delays.delete(id);resolve();},0);
            delays.set(id,resolve);
          });}
          let reply;
          try{if(!current())throw new Error("ReadInterrupted");reply=await read(cmd.read);}catch(error){const reported=current();failed();if(reported)throw error;return;}
          if(!current()){failed();return;}
          if(reply.kind==="fragment")quantum+=fragmentBytes(reply.value);
          tell({type:"read",serial:cmd.serial,reply});return;
        }
        default: if(cmd.id!=null)tell({type:"failed",id:cmd.id,error:"UnsupportedEffect",uncertain:false});return;
      }
      const moved=target(answer);
      // Complete the originating command before navigation/disposal.
      if(moved&&!stopped&&origin===guest){if(moved.reload)win?.location?.reload?.();else win?.location?.assign?.(moved.navigate);}
    }catch(error){if(cmd.id!=null&&!stopped&&origin===guest)tell({type:"failed",id:cmd.id,error:String(error?.message??"TransportFailed"),uncertain:error?.uncertain!==false});else throw error;}
  };
  const follow=()=>{transcript.follow=true;if(detached){cursor="0";startStream();}page.latest();};
  const read=async query=>{
    const response=await wire.request(`${base}/read`,{method:"POST",headers:{"content-type":"application/json"},body:stringify(query)});
    if(!response.ok)throw new Error("TransportFailed");return parse(await response.text());
  };
  // Page from the window's own seam; the core names each read it needs.
  const backfill=(forward=false)=>{
    if(!(forward?newer:older)||stopped||paused)return;
    if(forward)transcript.follow=false;
    tell({type:"page",newer:forward});
  };

  const stop=()=>{
    if(stopped)return;
    stopped=true;
    suspend();
    wire?.dispose?.();
    for(const [id,resolve] of delays){clock.clearTimeout(id);resolve();}
    delays.clear();
    for(const [url,id] of downloads){clock.clearTimeout(id);URL.revokeObjectURL(url);}
    downloads.clear();
    composer?.dispose();
    page.dispose();
    try {guest?.dispose();}
    finally {for(const cleanup of cleanups.splice(0))cleanup();}
  };
  listen(win,"pagehide",()=>guest?pause():stop());
  listen(options.signal,"abort",stop);
  if(options.signal?.aborted){stop();return stop;}

  try {
    wire??=transport.session(options.location??globalThis.location,{document,history:options.history??globalThis.history,storage:options.storage??safeStorage(win),fetch,clock});
    base=wire.base;
    const settingsResponse=await wire.request(`${base}/ui`);
    if(!settingsResponse.ok){
      const error=parse(await settingsResponse.text());
      throw new Error(error?.error==="Unauthorized"?"Unauthorized":"UiSettings");
    }
    const settings=parse(await settingsResponse.text());
    if(stopped)return stop;
    guest=options.core??await load(options.wasm??await wire.asset(new URL("./lh.wasm",import.meta.url)),{width:80,height:24,window:1024*1024,settings,meta:{id:pathId(options.location??globalThis.location)},program:{name:meta("lh-program"),title:meta("lh-title"),version:meta("lh-version")}});
    if(stopped){guest.dispose();guest=null;return stop;}
  }catch(error){
    if(!stopped)page.fail(transport.startupError(error));
    stop();
    return stop;
  }
  transcript=new Transcript(document,{root:page.transcript,onRow:action=>act(action),
    onArtifact:async name=>{
      try {const response=await wire.request(`${base}/artifact/${encodeURIComponent(name)}`);if(!response.ok)throw new Error("ArtifactRefused");
        const blob=await response.blob();
        if(stopped||paused)return;
        if(downloads.size===8){
          const [old,id]=downloads.entries().next().value;
          clock.clearTimeout(id);URL.revokeObjectURL(old);downloads.delete(old);
        }
        const url=URL.createObjectURL(blob);
        const id=clock.setTimeout(()=>{downloads.delete(url);URL.revokeObjectURL(url);},30_000);
        downloads.set(url,id);
        const link=document.createElement("a");link.href=url;link.download=String(name);link.click?.();
      }catch(error){report(error);}
    },
    onLink:async link=>{
      try {const response=await wire.request(`${base}/link`,{method:"POST",headers:{"content-type":"application/json"},body:stringify(link)});if(!response.ok)throw new Error("TransportFailed");const safe=href(parse(await response.text()).href);if(safe&&!stopped&&!paused)win?.open?.(safe,"_blank","noopener,noreferrer");}catch(error){report(error);}
    },
    onCopy:async text=>{
      if(stopped||paused)return;
      try {
        const clipboard=options.clipboard??globalThis.navigator?.clipboard;
        if(!clipboard?.writeText)throw new Error("ClipboardUnavailable");
        await clipboard.writeText(text);
        if(!stopped&&!paused){announce(ui.labels.copied);paint();}
      }catch(error){if(!stopped&&!paused){announce(ui.labels.copy_failed);paint();}}
    },
  });
  const keyed=({key,cursor:at,edge=true})=>{
    if(key.code==="up"||key.code==="down") {if(!ui.pick&&!edge)return false;}
    if(!ui.bound.some(bound=>keyName(bound)===keyName(key)))return false;
    tell({type:"key",key,cursor:at,at_ms:clock.wall()});return true;
  };
  composer=new Composer(page.field,{onChange:edit=>ui.prompt.conflict?tell({type:"reconcile",base:"",text:String(page.field.value)}):tell({type:"edit",...edit}),onKey:keyed,onReconcile:change=>tell({type:"reconcile",...change}),onApplied:()=>maybeAck()});
  function startStream() {
    if(stopped||paused)return;
    controller?.abort();
    const active=new AbortController();
    controller=active;
    const current=()=>!stopped&&!paused&&controller===active&&!active.signal.aborted;
    void wire.stream({
      from:cursor,
      signal:active.signal,
      onEvent:event=>{if(current())tell({type:"authority",event});},
      onOpen:()=>{if(current())tell({type:"transport",connected:true});},
      onLost:retry_ms=>{if(current())tell({type:"transport",connected:false,retry_ms});},
      onRefused:reason=>{if(current())tell({type:"transport",connected:false,refused:reason});},
      onCursor:id=>{if(current())cursor=id;},
    }).catch(error=>{if(current())report(error);});
  }
  listen(page.transcript,"scroll",()=>{transcript.follow=transcript.stuck();page.chipButton.hidden=transcript.follow;if(transcript.follow&&detached&&newer)backfill(true);else if(!transcript.follow&&page.transcript.scrollTop<48)backfill();});
  listen(page.send,"click",()=>{if(displayed)act(displayed.send);});
  listen(page.chipButton,"click",()=>act({type:"latest"}));
  listen(page.skip,"click",event=>{event.preventDefault?.();page.field.focus?.();});
  const onKeydown=event=>{
    if(document.activeElement===page.field||event.key!=="Escape")return;
    const key=keyboard(event);if(!key)return;event.preventDefault?.();keyed({key,cursor:bytesOf(page.field.value,page.field.selectionStart??0)});
  };
  function suspend(){paused=true;controller?.abort?.();controller=null;if(frame!==null)cancelRaf(frame);frame=null;if(timer!==null)clock.clearTimeout(timer);timer=null;}
  function pause(){if(stopped)return;suspend();wire?.cancel?.();tell({type:"unpresented"});}
  function resume(){if(stopped)return;paused=false;startStream();paint();if(ui.turn.busy&&timer===null)tell({type:"tick",now_ms:clock.wall()});}
  const onShow=event=>{if(event.persisted)resume();};
  const onVisibility=()=>{
    if(document.visibilityState==="hidden"){
      tell({type:"unpresented"});
      if(frame!==null)cancelRaf(frame);
      frame=null;
      if(timer!==null)clock.clearTimeout(timer);
      timer=null;
    }else if(!paused)tell({type:"tick",now_ms:clock.wall()});
  };
  listen(document,"keydown",onKeydown);
  listen(document,"visibilitychange",onVisibility);
  listen(win,"pageshow",onShow);
  tell({type:"tick",now_ms:clock.wall()});startStream();
  return stop;
}
export function pathId(location) {
  const parts = String(location?.pathname ?? "").split("/").filter(Boolean);
  if (parts[0] !== "s" || parts.length < 2) return "";
  const end = parts.at(-1) === "app.html" ? -1 : parts.length;
  const id = parts.slice(1, end);
  return id.length ? id.join("/") : "";
}

function safeStorage(win) {
  try {
    return win?.sessionStorage ?? null;
  } catch (error) {
    return null;
  }
}

/** A `#rrggbb` value, or nothing: a session's colour is never a guess. */
export function hex(value) {
  const text = String(value ?? "").trim();
  return /^#[0-9a-fA-F]{6}$/.test(text) ? text.toLowerCase() : null;
}

/** Relative luminance per WCAG 2.1, and the ratio between two colours. */
export function luminance(hex) {
  const value = String(hex).replace("#", "");
  const parts = [0, 2, 4].map((at) => parseInt(value.slice(at, at + 2), 16) / 255);
  const [r, g, b] = parts.map((c) => (c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4));
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}
export function contrast(a, b) {
  const [light, dark] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (light + 0.05) / (dark + 0.05);
}

/** `from` mixed toward `to` by `part` of the way, as `#rrggbb`. */
export function mix(from, to, part) {
  const read = (value) => [0, 2, 4].map((at) => parseInt(String(value).slice(at + 1, at + 3), 16));
  const [a, b] = [read(from), read(to)];
  const channels = a.map((channel, index) => Math.round(channel + (b[index] - channel) * part));
  return `#${channels.map((channel) => Math.max(0, Math.min(255, channel)).toString(16).padStart(2, "0")).join("")}`;
}

/**
 * The session's accent, made readable on the page's background: the token is
 * mixed toward white or black, a tenth at a time, until text drawn in it
 * passes 4.5:1. A colour that already passes is handed back unchanged.
 */
export function readable(accent, background = "#14161a") {
  const start = hex(accent);
  if (!start) return null;
  const bg = hex(background) ?? "#14161a";
  const toward = luminance(bg) > 0.5 ? "#000000" : "#ffffff";
  for (let step = 0; step <= 10; step += 1) {
    const mixed = mix(start, toward, step / 10);
    if (contrast(mixed, bg) >= 4.5) return mixed;
  }
  return mix(start, toward, 1);
}

/**
 * The page's own colours. The session's accent paints lines and bands as it
 * is, and the words it paints take a readable version of it; the theme keeps
 * every other colour it promises.
 */
export function colors(document, session) {
  const style = document.documentElement?.style;
  if (!style?.setProperty) return;
  const set = (name, value) => {
    if (value) style.setProperty(`--lh-${name}`, value);
    else style.removeProperty?.(`--lh-${name}`);
  };
  const computed = () => {
    try {
      return getComputedStyle(document.documentElement).getPropertyValue("--lh-bg");
    } catch (error) {
      return "";
    }
  };
  const accent = hex(session?.accent);
  const background = hex(session?.background) ?? hex(computed()) ?? "#14161a";
  set("accent", accent);
  set("accent-text", readable(accent, background));
  // The names the sheet reads: a colour set under any other is never drawn.
  set("fg", hex(session?.foreground));
  set("dim", hex(session?.secondary));
  set("bg", hex(session?.background));
}

function shell(document,root) {
  const el=(tag,css,text)=>{const node=document.createElement(tag);if(css)node.className=css;if(text!=null)node.textContent=text;return node;};
  const skip=el("a","lh-skip");skip.href="#lh-composer";
  const main=el("main","lh-main");const transcript=el("div","lh-transcript");transcript.id="lh-transcript";transcript.tabIndex=0;
  transcript.setAttribute?.("role","log");transcript.setAttribute?.("aria-live","off");
  const banner=el("header","lh-banner");transcript.append(banner);main.append(transcript);
  const foot=el("footer","lh-foot");const approval=el("section","lh-approval");const picker=el("div","lh-picker");
  const prompt=el("div","lh-prompt");const field=el("textarea","lh-field");field.id="lh-composer";field.rows=1;
  field.setAttribute?.("autocomplete","off");field.setAttribute?.("spellcheck","false");
  const send=el("button","lh-send");send.type="button";prompt.append(field,send);
  const status=el("div","lh-status");const chipButton=el("button","lh-chip");chipButton.type="button";chipButton.hidden=true;
  const announce=el("p","lh-announce");announce.setAttribute?.("role","status");announce.setAttribute?.("aria-live","polite");
  foot.append(chipButton,approval,picker,prompt,status);root.replaceChildren(skip,main,foot,announce);
  const textLine=runs=>{const line=el("p");for(const run of runs??[])line.append(el("span",classOf(run.s),run.t));return line;};
  let held={};
  let closePager=null;
  const surface={skip,transcript,field,send,chipButton,announce,pagerOpen:false,
    pager(text,label) {
      if(surface.pagerOpen)return Promise.reject(Object.assign(new Error("ClientCapacity"),{uncertain:false}));
      const dialog=el("dialog","lh-pager");const body=el("pre","lh-pager-text",text);
      body.tabIndex=0;dialog.setAttribute?.("aria-label",label);dialog.append(body);root.append(dialog);
      if(typeof dialog.showModal!=="function"){dialog.remove?.();return Promise.reject(Object.assign(new Error("UnsupportedEffect"),{uncertain:false}));}
      return new Promise(resolve=>{
        dialog.addEventListener?.("keydown",event=>{if(event.key==="Escape")event.stopPropagation?.();});
        const finish=()=>{
          surface.pagerOpen=false;
          dialog.remove?.();
          closePager=null;
          resolve();
        };
        closePager=finish;
        dialog.addEventListener?.("close",finish,{once:true});
        surface.pagerOpen=true;dialog.showModal();body.focus?.();
      });
    },
    dispose:()=>closePager?.(),
    latest:()=>{transcript.scrollTop=transcript.scrollHeight;chipButton.hidden=true;},
    fail:text=>{status.replaceChildren(el("span","lh-accent",text));field.disabled=true;send.disabled=true;},
    chrome(ui,act) {
      if(!ui)return;
      send.textContent=ui.labels.send;skip.textContent=ui.labels.skip;chipButton.textContent=ui.labels.latest;
      field.setAttribute?.("aria-label",ui.labels.prompt);transcript.setAttribute?.("aria-label",ui.labels.transcript);status.setAttribute?.("aria-label",ui.labels.status);
      send.disabled=!ui.can_send;
      approval.setAttribute?.("aria-label",ui.labels.approval);picker.setAttribute?.("aria-label",ui.labels.picker);picker.id="lh-picks";picker.setAttribute?.("role","listbox");
      field.setAttribute?.("role","combobox");field.setAttribute?.("aria-autocomplete","list");
      field.setAttribute?.("aria-controls",picker.id);field.setAttribute?.("aria-expanded",String(Boolean(ui.pick)));
      if(ui.pick)field.setAttribute?.("aria-activedescendant",`lh-pick-${ui.pick.revision}-${ui.pick.selected}`);
      else field.removeAttribute?.("aria-activedescendant");
      for(const [name,data] of [["banner",ui.banner],["status",ui.status],["approval",ui.approval],["pick",ui.pick]]) {
        const key=stringify(data);if(held[name]===key)continue;held[name]=key;
        if(name==="banner")banner.replaceChildren(...ui.banner.map(textLine));
        if(name==="status")status.replaceChildren(...ui.status.map(token=>{const node=el(token.action?"button":"span",classOf(token.style),token.text);if(token.action)node.addEventListener?.("click",()=>act(token.action));return node;}));
        if(name==="approval") {
          approval.hidden=!ui.approval;if(!ui.approval){approval.replaceChildren();continue;}
          const ask=ui.approval;const nodes=ask.lines.map(textLine);
          if(ask.further_label)nodes.push(el("p","lh-note",ask.further_label));
          if(ask.explanation)nodes.push(el("p","lh-note",ask.explanation));
          for(const choice of ask.choices){const button=el("button","lh-button",choice.label);button.type="button";button.disabled=ask.stale;button.addEventListener?.("click",()=>act(choice.action));nodes.push(button);}
          approval.replaceChildren(...nodes);
        }
        if(name==="pick") {
          picker.hidden=!ui.pick;if(!ui.pick){picker.replaceChildren();continue;}
          const pick=ui.pick;const nodes=pick.items.map((item,index)=>{const row=el("button","lh-pick-item");row.type="button";row.id=`lh-pick-${pick.revision}-${pick.first+index}`;row.tabIndex=-1;row.setAttribute?.("role","option");row.setAttribute?.("aria-selected",String(pick.selected===pick.first+index));row.append(el("span","lh-pick-label",item.label),el("span","lh-pick-detail",item.detail));row.addEventListener?.("click",()=>act({type:"pick",revision:pick.revision,index:pick.first+index,take:true}));return row;});
          nodes.push(el("p","lh-pick-count",pick.count));picker.replaceChildren(...nodes);
        }
      }
    },
  };return surface;
}
const booted=globalThis.document?.querySelector?.("#lh");
if(booted)void start({root:booted});
