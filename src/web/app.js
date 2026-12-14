import {renderTimeline} from "/stage-timeline.js";
import {AudioPlayer, clock, startsPlayback} from "/player.js";
import {Score} from "/score.js";
import {applyStatic, language, languageNames, languages, serverText, setLanguage, t} from "/i18n.js";
import {savePrompt, setupPrompts} from "/prompts.js";
import {setupProfile} from "/profile.js";

const $ = (id) => document.getElementById(id);
const STATES = ["idle","queued","running","pausing","paused","stopped","complete","failed"];
const statusText = (state) => STATES.includes(state) ? t("status."+state) : state;
const versions = new Map();
let active, epoch = 0, mode;
let modelReady = false;
let rawABC = "";
let reference = null;   // the song a cover follows: {id, title, seconds, abc}
const SONG_TYPE = "application/x-ace-song";   // a library song being dragged
// Language-model sampling: the defaults come from the service, once; the listener's changes stay.
let samplingDefaults=null;
function fillSampling(sampling){
  for(const [stage,values] of Object.entries(sampling)) for(const [name,value] of Object.entries(values)) {
    const field=$("form").elements.namedItem(`sampling.${stage}.${name}`);
    if(field) field.value=value;
  }
}
let scoreTimer, scorePending;
let scoreBusy = false;
let sheetTimings = [], sheetCursor, sheetEvent;
let view = "roll";
let seeking = false;
let submitted = 0;
let marks = new Set();
const waits = {audio:0,abc:0};
const metadataCells = new Map(["bpm","keyscale","timesignature","duration","language"].map((key)=>{
  const row=document.createElement("div"), dt=document.createElement("dt"), dd=document.createElement("dd");
  dt.dataset.i18n="meta."+key;
  row.append(dt,dd);
  $("metadata").append(row);
  return [key,dd];
}));
let currentState="idle", lastInfo, audioView=["paused",0,0];

// Server-side stages on one time axis (seconds since the request started).
let timeline = [], firstAudio, windowDecoded = false;
function timing(lane, label, event) {
  timeline.push({lane,label,stage:event.stage,start:Math.max(0,event.elapsed-event.seconds),end:event.elapsed,seconds:event.seconds});
  drawTimeline();
}
function drawTimeline() {
  renderTimeline($("timeline"), $("timing-summary"), timeline, firstAudio, currentState === "complete");
}
$("copy-log").onclick=async()=>{
  const lines=[...$("trace").children].map((item,index)=>`${index+1}. ${item.textContent}`);
  await navigator.clipboard.writeText(lines.join("\n"));
  $("copy-log").textContent=t("trace.copied");
  setTimeout(()=>{ $("copy-log").textContent=t("trace.copy"); },1500);
};

function trace(label, seconds) {
  const item=document.createElement("li");
  item.textContent=Number.isFinite(seconds)?`${label}: ${seconds.toFixed(2)} s`:label;
  $("trace").append(item);
}

function error(message) { $("notice").textContent = message ? serverText(message) : ""; }
function metric(kind, seconds) {
  if (active) api(`/api/sessions/${active.id}/metrics`,{kind,seconds}).catch(()=>{});
}
function mark(kind) {
  if (!submitted || marks.has(kind)) return;
  marks.add(kind);
  const seconds=(performance.now()-submitted)/1000;
  trace(t("trace."+kind),seconds);
  metric(kind,seconds);
}
function buffering(track, state) {
  if (state==="buffering" && !waits[track]) waits[track]=performance.now();
  if (state!=="buffering" && waits[track]) {
    if (state==="playing") metric(track+"_buffer",(performance.now()-waits[track])/1000);
    waits[track]=0;
  }
}

const ICON={
  play:'<svg viewBox="0 0 24 24" width="20" height="20" aria-hidden="true"><path fill="currentColor" d="M7 4l14 8-14 8z"/></svg>',
  pause:'<svg viewBox="0 0 24 24" width="20" height="20" aria-hidden="true"><path fill="currentColor" d="M6 4h4v16H6zM14 4h4v16h-4z"/></svg>',
  previous:'<svg viewBox="0 0 24 24" width="20" height="20" aria-hidden="true"><path fill="currentColor" d="M5 5h2.5v14H5zM20 5v14L9 12z"/></svg>',
  back:'<svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true"><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" d="M4 4v5h5M4.6 9A8 8 0 1 1 4 13"/><text x="12.2" y="15.6" text-anchor="middle" font-size="7" font-weight="700" fill="currentColor">10</text></svg>',
  restart:'<svg viewBox="0 0 24 24" width="18" height="18" aria-hidden="true"><path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" d="M4 4v5h5M4.6 9A8 8 0 1 1 4 13"/></svg>',
  next:'<svg viewBox="0 0 24 24" width="20" height="20" aria-hidden="true"><path fill="currentColor" d="M16.500 5H19v14h-2.500zM4 5l11 7-11 7z"/></svg>',
};
// While a song plays, the play bar glows with its low frequencies.
let pulsing=false, glow=0;
function pulse() {
  if(pulsing || window.matchMedia("(prefers-reduced-motion: reduce)").matches) return;
  pulsing=true;
  const frame=()=>{
    const level=player.requested ? Math.min(1,Math.max(0,(player.bass()-0.45)/0.5)) : 0;
    // Rise at once with a hit, fall back slowly.
    glow=level>glow ? level : glow*0.9;
    document.querySelector(".playbar").style.setProperty("--pulse",glow.toFixed(3));
    if(player.requested || glow>0.01) requestAnimationFrame(frame); else pulsing=false;
  };
  requestAnimationFrame(frame);
}
// The glow takes the colour of the brightest, most saturated part of the cover.
$("bar-cover").onload=()=>{
  const canvas=document.createElement("canvas"), context=canvas.getContext("2d");
  canvas.width=canvas.height=16;
  context.drawImage($("bar-cover"),0,0,16,16);
  const pixels=context.getImageData(0,0,16,16).data;
  let best=[255,255,255], score=-1;
  for(let i=0;i<pixels.length;i+=4) {
    const high=Math.max(pixels[i],pixels[i+1],pixels[i+2]), low=Math.min(pixels[i],pixels[i+1],pixels[i+2]);
    if((high-low)*high>score) { score=(high-low)*high; best=[pixels[i],pixels[i+1],pixels[i+2]]; }
  }
  document.querySelector(".playbar").style.setProperty("--glow",best.join(" "));
};
// Audio can be made from a finished, unedited score: a new version keeps the score as it is.
// An imported or edited score makes a new song instead (a cover), with the description and
// lyrics in the form.
function showScoreActions() {
  const own=active&&active.status==="complete"&&rawABC&&!score.edited;
  $("score-audio").disabled=!modelReady||!(own||(score.edited&&score.source));
  $("score-undo").disabled=!score.history?.length;
  $("score-copy").disabled=$("score-download").disabled=!score.source;
  $("song-score").disabled=!active||active.status!=="complete";
  showGenerate();
}
// With a reference song, the cover waits for that song's score — unless it only lends its
// style, which needs no score. Running songs never block Generate: submitting while they
// run adds another song to the queue, and the strip in the library shows what is running.
function showGenerate() {
  // Client-only: generating here is off, but Generate routes to the paired node —
  // the local model's readiness says nothing about that.
  $("generate").disabled=(!modelReady&&!clientOnly)||Boolean(reference&&!reference.abc&&!reference.styleOnly);
  if($("generate").dataset.i18n!=="model.offline.button") {
    const busy=["queued","running","pausing"].includes(currentState);
    $("generate").textContent=busy?t("compose.add_queue"):t("compose.generate");
  }
}
// Set when a cover was clicked: play as soon as the song's first audio is here.
let autoplay=false;
function showAudio(state, position, frontier) {
  audioView=[state,position,frontier];
  const isReady = frontier > 0;
  $("play").disabled = !isReady;
  $("replay").disabled = !isReady;
  $("back-audio").disabled = !isReady;
  $("seek").disabled = !isReady;
  // Replacing the icon under the pointer between press and release would swallow the click.
  const icon = player.requested ? "pause" : "play";
  if ($("play").dataset.icon !== icon) { $("play").dataset.icon = icon; $("play").innerHTML = ICON[icon]; }
  if (player.requested) pulse();
  // The cover of the song that is playing shows a pause mark.
  document.querySelectorAll(".cover-play").forEach((button)=>{
    button.dataset.playing=String(button.dataset.session===active?.id && player.requested);
  });
  $("audio-state").textContent = isReady ? t("player."+state) : t(active ? "now.waiting" : "now.empty");
  $("clock").textContent = clock(position);
  $("clock-total").textContent = clock(frontier);
  $("seek").style.setProperty("--played",`${frontier ? 100*position/frontier : 0}%`);
  $("frontier").textContent = isReady ? t("now.playable",{seconds:frontier.toFixed(1)}) : "";
  if (!seeking) { $("seek").max=frontier; $("seek").value=position; }
  $("cut").max=frontier;
  $("retake").disabled=!modelReady||!isReady;
  buffering("audio",state);
  if (state==="playing") mark("audio_first_render");
}

function showScore(state, position, frontier) {
  $("play-score").dataset.icon=score.wanted?"pause":"play";
  labelGlyph($("play-score"),score.wanted?"score.pause":"score.play");
  $("score-position").textContent=`${clock(position)} / ${clock(frontier)}`;
  $("seek-score").max=frontier;
  $("seek-score").value=position;
  $("score-buffer").textContent=state==="buffering"?t("score.wait"):"";
  moveSheetCursor(position);
  buffering("abc",state);
  if (state==="playing") mark("abc_first_render");
}

function drawSheet() {
  if (!score.model || view!=="sheet") return;
  const sheet=$("sheet-view"), viewport=sheet.parentElement;
  const scrollTop=viewport.scrollTop;
  const [visual]=ABCJS.renderAbc(sheet, score.source, {
    responsive:"resize", staffwidth:640, selectTypes:["note"],
    clickListener:(element)=>{
      const event=sheetTimings.find((item)=>item.startCharArray?.includes(element.startChar));
      if(event) score.seek(event.milliseconds/1000);
    },
  });
  viewport.scrollTop=scrollTop;
  sheetTimings=(visual?.setTiming()||[]).filter((event)=>event.type==="event"&&Number.isFinite(event.left));
  sheetCursor=document.createElementNS("http://www.w3.org/2000/svg","line");
  sheetCursor.classList.add("sheet-cursor");
  sheetCursor.setAttribute("aria-hidden","true");
  sheetEvent=undefined;
  moveSheetCursor(score.position);
}

function moveSheetCursor(seconds) {
  if(view!=="sheet"||!sheetCursor||!sheetTimings.length) return;
  const event=sheetTimings.findLast((item)=>item.milliseconds<=seconds*1000)||sheetTimings[0];
  if(event===sheetEvent) return;
  const svg=event.elements?.flat().find((node)=>node?.ownerSVGElement)?.ownerSVGElement||$("sheet-view").querySelector("svg");
  if(!svg) return;
  const newLine=!sheetEvent||sheetEvent.line!==event.line;
  sheetEvent=event;
  sheetCursor.setAttribute("x1",event.left);
  sheetCursor.setAttribute("x2",event.left);
  sheetCursor.setAttribute("y1",event.top);
  sheetCursor.setAttribute("y2",event.top+event.height);
  if(sheetCursor.parentNode!==svg) svg.append(sheetCursor);
  if(newLine && score.wanted) {
    const viewport=$("sheet-view").parentElement;
    const bounds=viewport.getBoundingClientRect(), cursor=sheetCursor.getBoundingClientRect();
    if(cursor.bottom>bounds.bottom||cursor.top<bounds.top) viewport.scrollTop+=cursor.top-bounds.top-24;
  }
}

function onScore(model, edited) {
  if (document.activeElement!==$("abc-source") || edited) $("abc-source").value=model.source;
  $("roll-hint").hidden=model.notes.length>0;
  $("play-score").disabled=!model.limit;
  // Redoing from a bar needs a song whose own score stands behind it; an uploaded or
  // audio-only song's transcribed score can only make a cover, so say why the button rests.
  const retake=$("score-retake");
  const own=Boolean(active?.options?.abc)&&!active?.options?.upload;
  retake.disabled=!modelReady||edited||!model.bars||!own;
  retake.title=!modelReady?t("model.warming.note"):edited?t("score.retake.edited"):!own?t("score.retake.own"):t("score.retake");
  showScoreActions();
  showScore(score.wanted?"playing":"paused",score.position,model.limit);
  drawSheet();
  if (model.limit && !edited) mark("abc_playable");
}

const player = new AudioPlayer($("waveform"), showAudio);
const score = new Score($("roll"),showScore,onScore,error);
const scoreWorker = new Worker("/score-worker.js");

function requestScore(source, closed, token) {
  if (!source || score.edited || (score.finished && score.source===source)) return;
  scorePending={source,closed,epoch:token};
  scheduleScore();
}

function scheduleScore() {
  if (scoreBusy || scoreTimer || !scorePending) return;
  scoreTimer=setTimeout(()=>{
    scoreTimer=undefined;
    const pending=scorePending;
    scorePending=undefined;
    if (!pending || pending.epoch!==epoch) return;
    scoreBusy=true;
    scoreWorker.postMessage(pending);
  },scorePending.closed?0:130);
}

scoreWorker.onmessage=({data})=>{
  scoreBusy=false;
  if (data.epoch===epoch && !score.edited) {
    if (data.error && data.closed) error(data.error);
    if (data.model) score.updateModel(data.model,data.closed);
  }
  scheduleScore();
};

// The service names the page files it serves in every reply. When the service is updated
// and restarted under an open page, the page's code is older than the service's replies:
// it asks to be reloaded instead of misreading them.
let pageVersion=null;
function notePageVersion(response) {
  const version=response.headers.get("X-Page-Version");
  if (!version) return;
  if (pageVersion===null) { pageVersion=version; return; }
  if (version===pageVersion) return;
  const notice=$("page-update");
  notice.hidden=false;
  // In the top layer it shows above an open dialog; reopening it puts it above a newer one.
  try {
    if (notice.matches(":popover-open")) notice.hidePopover();
    notice.showPopover();
  } catch { /* without popovers it is an ordinary fixed bar */ }
}
$("page-reload").onclick=()=>location.reload();
// A page left open with nothing to do still notices, while it is on screen.
setInterval(()=>{
  if (document.visibilityState==="visible") fetch("/api/settings").then(notePageVersion).catch(()=>{});
},30000);

async function api(path, data) {
  const response=await fetch(path,data===undefined?{}:{
    method:"POST",headers:{"Content-Type":"application/json"},body:JSON.stringify(data),
  });
  notePageVersion(response);
  if (!response.ok) {
    const message=(await response.json().catch(()=>({}))).error;
    const error=new Error(message||t("error.request",{status:response.status}));
    error.status=response.status;
    throw error;
  }
  return response;
}

const THUMB='<svg viewBox="0 0 24 24" width="16" height="16" aria-hidden="true"><path fill="currentColor" d="M2 10h4v11H2zM8 21h9.2a2 2 0 0 0 1.9-1.4l2.6-7.5a2 2 0 0 0-1.9-2.6H14l.8-4.2a2.3 2.3 0 0 0-2.2-2.7L8 9.2z"/></svg>';
function stored(key) { try { return localStorage.getItem(key); } catch { return null; } }
function store(key, value) { try { localStorage.setItem(key,value); } catch { /* storage may be unavailable */ } }

let collections={workspaces:[],playlists:[]};
let workspace=stored("workspace")||"default", playlist="", sort=stored("sort")||"newest", likedFilter=stored("liked-filter")==="1";
const workspaceName=(item)=>item.name||t("library.default_workspace");
function choice(value, text) {
  const option=document.createElement("option");
  option.value=value;
  option.textContent=text;
  return option;
}
function showCollections() {
  if(!collections.workspaces.some((item)=>item.id===workspace)) workspace="default";
  if(!collections.playlists.some((item)=>item.id===playlist)) playlist="";
  $("workspace").replaceChildren(...collections.workspaces.map((item)=>choice(item.id,workspaceName(item))));
  $("workspace").value=workspace;
  $("song-workspace").replaceChildren(...collections.workspaces.map((item)=>choice(item.id,workspaceName(item))));
  if(active?.song) $("song-workspace").value=active.song.workspace;
  $("playlist-filter").replaceChildren(choice("",t("library.all_songs")),...collections.playlists.map((item)=>choice(item.id,item.name)));
  $("playlist-filter").value=playlist;
  // Which playlists hold the current song.
  const items=$("song-playlist-items");
  items.replaceChildren();
  if(!collections.playlists.length) {
    const note=document.createElement("p");
    note.textContent=t("song.no_playlists");
    items.append(note);
  }
  for(const item of collections.playlists) {
    const label=document.createElement("label"), box=document.createElement("input"), name=document.createElement("span");
    box.type="checkbox";
    box.checked=Boolean(active)&&item.songs.includes(active.id);
    box.disabled=!active;
    box.onchange=()=>changeLibrary(box.checked?"add_song":"remove_song",{id:item.id,song:active.id}).catch((e)=>error(e.message));
    name.textContent=item.name;
    label.append(box,name);
    items.append(label);
  }
}
async function loadLibrary() {
  collections=await (await api("/api/library")).json();
  showCollections();
}
async function changeLibrary(action, values) {
  collections=await (await api("/api/library",{action,...values})).json();
  showCollections();
  loadHistory();
}
document.querySelectorAll("[data-library]").forEach((button)=>button.onclick=async()=>{
  const action=button.dataset.library, [verb,noun]=action.split("_");
  $("library-menu").open=false;
  const current=noun==="workspace"?collections.workspaces.find((item)=>item.id===workspace):collections.playlists.find((item)=>item.id===playlist);
  try {
    if(verb==="create") {
      const name=window.prompt(t("library.name"));
      if(!name) return;
      await changeLibrary(action,{name});
      // Show the new one.
      if(noun==="workspace") { workspace=collections.workspaces.at(-1).id; store("workspace",workspace); }
      else playlist=collections.playlists.at(-1).id;
      showCollections();
      loadHistory();
    } else if(current && verb==="rename") {
      const name=window.prompt(t("library.name"),noun==="workspace"?workspaceName(current):current.name);
      if(name) await changeLibrary(action,{id:current.id,name});
    } else if(current && verb==="delete") {
      await changeLibrary(action,{id:current.id});
    }
  } catch(e) { error(e.message); }
});
$("workspace").onchange=()=>{ workspace=$("workspace").value; store("workspace",workspace); loadHistory(); };
$("playlist-filter").onchange=()=>{ playlist=$("playlist-filter").value; loadHistory(); };
$("sort").value=sort;
$("sort").onchange=()=>{ sort=$("sort").value; store("sort",sort); loadHistory(); };
// Liked-only is a state, not a sort: the sort still orders whatever the filter shows.
$("liked-filter").setAttribute("aria-pressed",String(likedFilter));
$("liked-filter").onclick=()=>{
  likedFilter=!likedFilter;
  store("liked-filter",likedFilter?"1":"0");
  $("liked-filter").setAttribute("aria-pressed",String(likedFilter));
  loadHistory();
};
function showView(mode) {
  $("history-list").dataset.view=mode;
  document.querySelectorAll("[data-mode]").forEach((button)=>button.setAttribute("aria-pressed",String(button.dataset.mode===mode)));
}
document.querySelectorAll("[data-mode]").forEach((button)=>button.onclick=()=>{ store("view-mode",button.dataset.mode); showView(button.dataset.mode); });
showView(stored("view-mode")||"list");

// A click on a cover plays that song; on the playing song it pauses.
async function playSong(id) {
  try {
    if(active?.id===id) { await player.toggle(); return; }
    player.initialize().catch(()=>{});      // start the audio output inside the click
    autoplay=true;
    openVersion(await (await api(`/api/sessions/${id}`)).json());
  } catch(e) { error(e.message); }
}
// The song before or after the current one, in the order the library shows.
function neighbour(step) {
  const order=[...document.querySelectorAll("#history-list .cover-play")].map((button)=>button.dataset.session);
  return order[order.indexOf(active?.id)+step];
}

// The current song's title, rating, cover and place in the library.
function showSong() {
  const song=active?.song;
  $("song-head").hidden=$("song-place").hidden=!song;
  if(!song) return;
  $("song-cover").src=$("bar-cover").src=song.cover;
  $("bar-cover-play").hidden=false;
  $("bar-like").disabled=$("bar-dislike").disabled=false;
  $("bar-like").setAttribute("aria-pressed",String(song.rating>0));
  $("bar-dislike").setAttribute("aria-pressed",String(song.rating<0));
  $("previous").disabled=!neighbour(-1);
  $("next").disabled=!neighbour(1);
  if(document.activeElement!==$("song-title")) $("song-title").value=song.title;
  $("bar-title").textContent=song.title;
  $("song-like").setAttribute("aria-pressed",String(song.rating>0));
  $("song-dislike").setAttribute("aria-pressed",String(song.rating<0));
  $("song-workspace").value=song.workspace;
}
async function updateSong(id, changes) {
  const song=await (await api(`/api/sessions/${id}/song`,changes)).json();
  if(versions.has(id)) versions.get(id).song=song;
  if(active?.id===id) showSong();
  loadHistory();
}
// Pressing the rating a song already has clears it.
const rate=(id,current,value)=>updateSong(id,{rating:current===value?0:value}).catch((e)=>error(e.message));
for(const [name,value] of [["like",1],["dislike",-1]]) {
  for(const place of ["song","bar"]) {
    $(`${place}-${name}`).innerHTML=THUMB;
    $(`${place}-${name}`).onclick=()=>rate(active.id,active.song.rating,value);
  }
}
$("back-audio").innerHTML=ICON.back;
$("replay").innerHTML=ICON.restart;
$("previous").innerHTML=ICON.previous;
$("next").innerHTML=ICON.next;
$("previous").onclick=()=>{ const id=neighbour(-1); if(id) playSong(id); };
$("next").onclick=()=>{ const id=neighbour(1); if(id) playSong(id); };
$("song-cover-play").onclick=$("bar-cover-play").onclick=()=>player.toggle().catch((e)=>error(e.message));
$("song-title").onchange=()=>updateSong(active.id,{title:$("song-title").value.trim()}).catch((e)=>error(e.message));
$("song-title").onkeydown=(event)=>{ if(event.key==="Enter") $("song-title").blur(); };
$("song-workspace").onchange=()=>updateSong(active.id,{workspace:$("song-workspace").value}).catch((e)=>error(e.message));
$("change-cover").onclick=()=>$("cover-file").click();
$("cover-file").onchange=async(event)=>{
  const file=event.target.files[0];
  if(!file||!active) return;
  try {
    const response=await fetch(`/api/sessions/${active.id}/cover`,{method:"POST",headers:{"Content-Type":file.type},body:file});
    if(!response.ok) throw new Error(t("error.request",{status:response.status}));
    active.song=await response.json();
    showSong();
    loadHistory();
  } catch(e) { error(e.message); }
};

let historyTimer, historyRequest=0, historyOffset=0, historyDay, historyMore=false, historyLoading=false;
// Days the user folded away, by their heading text.
const folded=new Set();
function showDay(heading) {
  const closed=folded.has(heading.dataset.day);
  heading.querySelector("button").setAttribute("aria-expanded",String(!closed));
  let count=0;
  for(let row=heading.nextElementSibling; row && !row.classList.contains("day"); row=row.nextElementSibling) {
    row.hidden=closed;
    count++;
  }
  heading.querySelector(".day-count").textContent=count;
}
async function loadHistory(append=false) {
  const request=++historyRequest;
  if(!append) { historyOffset=0; historyDay=undefined; }
  historyLoading=true;
  const params=new URLSearchParams({q:$("history-query").value,offset:historyOffset,workspace,playlist,sort});
  if(likedFilter) params.set("liked","1");
  try {
    const page=await (await api(`/api/sessions?${params}`)).json();
    if(request!==historyRequest) return;
    const list=$("history-list");
    if(!append) list.replaceChildren();
    for(const item of page.sessions) {
      // Group by day when the order is by time.
      const day=new Date(item.updated*1000).toLocaleDateString(language,{weekday:"long",month:"short",day:"numeric"});
      if(sort!=="liked" && day!==historyDay) {
        const heading=document.createElement("li"), toggle=document.createElement("button"), name=document.createElement("span"), count=document.createElement("span");
        heading.className="day";
        heading.dataset.day=historyDay=day;
        toggle.type="button";
        name.textContent=day;
        count.className="day-count";
        toggle.append(name,count);
        toggle.onclick=()=>{ folded.has(day)?folded.delete(day):folded.add(day); showDay(heading); };
        heading.append(toggle);
        list.append(heading);
      }
      const li=document.createElement("li"), open=document.createElement("button"), cover=document.createElement("img");
      const play=document.createElement("button"), mark=document.createElement("span");
      const title=document.createElement("span"), caption=document.createElement("span"), facts=document.createElement("span"), rating=document.createElement("span");
      li.className="song";
      li.dataset.rating=item.rating;
      li.dataset.status=item.status;
      li.draggable=true;
      li.addEventListener("dragstart",(e)=>{
        e.dataTransfer.setData(SONG_TYPE,JSON.stringify({id:item.id,title:item.title,seconds:item.seconds}));
        e.dataTransfer.setData("text/plain",item.title);
        e.dataTransfer.effectAllowed="copy";
      });
      open.type="button";
      open.className="song-open";
      open.dataset.session=item.id;
      open.setAttribute("aria-current",String(active?.id===item.id));
      cover.className="cover";
      cover.loading="lazy";
      cover.alt="";
      cover.src=item.cover;
      play.type="button";
      play.className="cover-play";
      play.dataset.session=item.id;
      play.dataset.playing=String(active?.id===item.id && player.requested);
      play.setAttribute("aria-label",`${t("now.play")}: ${item.title}`);
      mark.className="play-mark";
      mark.innerHTML=ICON.play+ICON.pause;
      play.append(cover,mark);
      play.onclick=()=>playSong(item.id);
      title.className="song-title";
      title.textContent=item.title;
      caption.className="song-caption";
      caption.textContent=item.caption;
      facts.className="song-facts";
      facts.textContent=item.status==="complete"?clock(item.seconds):`${clock(item.seconds)}  ${statusText(item.status)}`;
      open.append(title,caption,facts);
      open.onclick=async()=>{
        autoplay=false;
        try { openVersion(await (await api(`/api/sessions/${item.id}`)).json(),false,true); }
        catch(e) { error(e.message); }
      };
      rating.className="song-rate";
      for(const [value,key] of [[1,"song.like"],[-1,"song.dislike"]]) {
        const button=document.createElement("button");
        button.type="button";
        button.className="rate";
        button.innerHTML=THUMB;
        button.dataset.value=value;
        button.title=t(key);
        button.setAttribute("aria-label",t(key));
        button.setAttribute("aria-pressed",String(item.rating===value));
        button.onclick=()=>rate(item.id,item.rating,value);
        rating.append(button);
      }
      // Per-track actions: every song can seed the next one.
      const menu=document.createElement("details");
      menu.className="menu song-menu";
      const summary=document.createElement("summary");
      summary.textContent="⋯";
      summary.setAttribute("aria-label",t("song.more"));
      const items=document.createElement("div");
      items.className="menu-items";
      const addItem=(key,handler,danger)=>{
        const entry=document.createElement("button");
        entry.type="button";
        entry.textContent=t(key);
        if(danger) entry.className="danger";
        entry.onclick=()=>{ menu.open=false; handler(); };
        items.append(entry);
      };
      addItem("song.new_version",()=>newVersion(item.id).catch((e)=>error(e.message)));
      addItem("song.continue",()=>continueSong(item).catch((e)=>error(e.message)));
      addItem("song.move_workspace",()=>openMoveDialog(item));
      addItem("song.stem_split",async()=>{
        try {
          openVersion(await (await api(`/api/sessions/${item.id}`)).json(),false,true);
          await splitStems(item.id);
        } catch(e) { error(e.message); }
      });
      addItem("song.delete",()=>deleteSong(item.id),true);
      menu.append(summary,items);
      li.append(play,open,rating,menu);
      list.append(li);
    }
    historyOffset+=page.sessions.length;
    historyMore=page.more;
    list.querySelectorAll(".day").forEach(showDay);
    $("previous").disabled=!neighbour(-1);
    $("next").disabled=!neighbour(1);
    $("history-status").textContent=list.children.length?"":t($("history-query").value||playlist?"history.none":"history.empty");
  } catch(e) {
    if(request===historyRequest) $("history-status").textContent=serverText(e.message);
  }
  if(request===historyRequest) {
    historyLoading=false;
    // Keep loading while the list does not fill its box (folded days, tall windows).
    if(historyMore && nearEnd()) loadHistory(true);
  }
}

$("history-query").oninput=()=>{
  clearTimeout(historyTimer);
  historyTimer=setTimeout(()=>loadHistory(),180);
};
// The next page loads near the end of the list: of its own scroll box on wide windows,
// of the page where the list is as tall as its songs.
function nearEnd() {
  const list=$("history-list");
  if(getComputedStyle(list).overflowY==="visible") return list.getBoundingClientRect().bottom<window.innerHeight+300;
  return list.scrollTop+list.clientHeight>list.scrollHeight-300;
}
const loadMore=()=>{ if(historyMore && !historyLoading && nearEnd()) loadHistory(true); };
$("history-list").onscroll=loadMore;
window.addEventListener("scroll",loadMore,{passive:true});
window.addEventListener("resize",loadMore);

// Per-track actions: every song can seed the next one — a version, a continuation, stems,
// or removal. That is the circular workflow: music makes music.
function requestFromOptions(options, song) {
  const request={caption:options.caption||"",lyrics:options.lyrics||"",workspace:song?.workspace||workspace,seed:-1};
  for(const key of ["abc","music","duration","max_duration","bpm","keyscale","timesignature","redo","sampler","steps","cfg_scale","sampling","concurrency","score_batch","streaming","score"]) {
    if(options[key]!==undefined&&options[key]!==null) request[key]=options[key];
  }
  return request;
}
// A new version: the same recipe with a fresh seed — an instant variant of the song.
async function newVersion(id) {
  const version=versions.get(id)||await (await api(`/api/sessions/${id}`)).json();
  const created=await (await api("/api/sessions",requestFromOptions(version.options,version.song))).json();
  loadHistory();
  openVersion(created,true,true);
}
// Continue: the song becomes its own reference, and the form suggests a longer length.
async function continueSong(row) {
  await setReference(row);
  const duration=$("form").elements.duration;
  if(!duration.value&&row.seconds>0) duration.value=Math.round(row.seconds*1.5);
  $("compose-pane").scrollIntoView({behavior:"smooth",block:"start"});
}
// Stem split: demucs runs in the tools folder's own environment; the result streams into
// the song dialog, each stem playable and downloadable.
async function splitStems(id) {
  const box=$("stems-box"), list=$("stems-list");
  box.hidden=false;
  list.replaceChildren();
  const working=document.createElement("p");
  working.className="hint";
  working.textContent=t("song.stems.working");
  list.append(working);
  try {
    const result=await (await api(`/api/sessions/${id}/stems`,{})).json();
    list.replaceChildren();
    for(const name of Object.keys(result.stems||{})) {
      const row=document.createElement("div");
      row.className="stem-row";
      const label=document.createElement("span");
      label.className="stem-name";
      label.textContent=name;
      const audio=document.createElement("audio");
      audio.controls=true;
      audio.preload="none";
      audio.src=`/api/sessions/${id}/stems?name=${encodeURIComponent(name)}`;
      const download=document.createElement("a");
      download.className="link";
      download.href=audio.src;
      download.download=`${name}.wav`;
      download.textContent=t("song.stems.download");
      row.append(label,audio,download);
      list.append(row);
    }
  } catch(e) {
    list.replaceChildren();
    const failure=document.createElement("p");
    failure.className="hint";
    failure.textContent=serverText(e.message);
    list.append(failure);
  }
}
// Move a song between workspaces, from the row menu, without opening the song.
function openMoveDialog(item) {
  const current=item.workspace||"default";
  const home=collections.workspaces.find((space)=>space.id===current);
  $("move-song").textContent=`${item.title} · ${workspaceName(home||{name:current})}`;
  const list=$("move-list");
  list.replaceChildren();
  for(const space of collections.workspaces) {
    const button=document.createElement("button");
    button.type="button";
    button.textContent=workspaceName(space);
    button.disabled=space.id===current;
    button.onclick=async()=>{
      try {
        await updateSong(item.id,{workspace:space.id});
        $("move-dialog").close();
      } catch(e) { error(e.message); }
    };
    list.append(button);
  }
  $("move-dialog").showModal();
}
$("move-close").onclick=()=>$("move-dialog").close();
// Delete: a finished song and its whole folder leave the library for good.
async function deleteSong(id) {
  const version=versions.get(id);
  const title=version?.song?.title||id.slice(0,8);
  if(!confirm(t("song.delete.confirm",{title}))) return;
  try {
    const response=await fetch(`/api/sessions/${id}`,{method:"DELETE"});
    if(!response.ok) throw new Error((await response.json().catch(()=>({}))).error||t("error.request",{status:response.status}));
    versions.delete(id);
    if(active?.id===id) resetSongView();
    loadHistory();
  } catch(e) { error(e.message); }
}
function resetSongView() {
  epoch++;                      // retire any watch loop of the deleted song
  active=undefined;
  player.reset();
  changeState("idle");
  $("song-head").hidden=$("song-place").hidden=true;
  $("song-title").value="";
  $("seed").textContent="";
  $("song-caption").textContent="";
  $("song-lyrics").textContent="";
  $("stems-box").hidden=true;
  $("stems-list").replaceChildren();
  setMetadata({});
  $("bar-cover-play").hidden=true;
  $("bar-title").textContent="";
  $("download-box").hidden=true;
  showAudio("paused",0,0);
  $("song-dialog").close();
}

// The queue strip: what generates now and what waits behind it, from the service's own
// report. Generate never blocks on it — new songs join the queue.
const stripCache=new Map();
let stripWasActive=false;
async function jobControl(id, action) {
  try { await (await api(`/api/sessions/${id}/${action}`,{})).json(); }
  catch(e) { error(e.message); }
  setTimeout(refreshProgress,250);
}
function progressRow(version, running) {
  const item=document.createElement("div");
  item.className="progress-item";
  const row=document.createElement("div");
  row.className="progress-row";
  const title=document.createElement("span");
  title.className="progress-title";
  title.textContent=version.song?.title||version.id.slice(0,8);
  row.append(title);
  const done=version.samples||0;
  const target=Math.round((version.options?.duration||0)*48000);
  const time=document.createElement("span");
  time.className="progress-time";
  time.textContent=target?`${clock(done/48000)} / ${clock(target)}`:clock(done/48000);
  row.append(time);
  if(running) {
    const stage=document.createElement("span");
    stage.className="progress-stage";
    stage.textContent=done>0?t("queue.rendering"):t("queue.planning");
    row.append(stage);
    const actions=document.createElement("div");
    actions.className="progress-row";
    const paused=version.status==="paused";
    const pause=document.createElement("button");
    pause.type="button";
    pause.textContent=paused?t("compose.resume"):t("compose.pause");
    pause.onclick=()=>jobControl(version.id,paused?"resume":"pause");
    const stop=document.createElement("button");
    stop.type="button";
    stop.textContent=t("compose.stop");
    stop.onclick=()=>jobControl(version.id,"stop");
    actions.append(pause,stop);
    item.append(row,actions);
    if(target>0) {
      const bar=document.createElement("div");
      bar.className="progress-bar";
      const fill=document.createElement("i");
      fill.style.width=`${Math.min(100,(100*done)/target).toFixed(1)}%`;
      bar.append(fill);
      item.append(bar);
    }
    return item;
  }
  const cancel=document.createElement("button");
  cancel.type="button";
  cancel.textContent=t("queue.cancel");
  cancel.onclick=()=>jobControl(version.id,"stop");
  item.append(row,cancel);
  return item;
}
async function refreshProgress() {
  if(mode!=="live") return;
  let info;
  try { info=await (await api("/api/info")).json(); } catch { return; }
  const strip=$("in-progress");
  const current=info.current||[], queued=info.queued||[];
  if(!current.length&&!queued.length) {
    strip.hidden=true;
    if(stripWasActive) { stripWasActive=false; strip.replaceChildren(); stripCache.clear(); loadHistory(); }
    return;
  }
  stripWasActive=true;
  strip.hidden=false;
  strip.replaceChildren();
  for(const id of [...current,...queued]) {
    const cached=stripCache.get(id);
    if(!cached||Date.now()-cached.at>1200) {
      try { stripCache.set(id,{version:await (await api(`/api/sessions/${id}`)).json(),at:Date.now()}); }
      catch { continue; }
    }
    strip.append(progressRow(stripCache.get(id).version,current.includes(id)));
  }
}
setInterval(refreshProgress,2000);
function flash(button, key) {
  const original=button.dataset.i18n;
  button.textContent=t(key);
  setTimeout(()=>{ button.textContent=t(original); },1500);
}
document.querySelectorAll("[data-copy]").forEach((button)=>button.onclick=async()=>{
  await navigator.clipboard.writeText($(button.dataset.copy).textContent);
  flash(button,"song.copied");
});
setupPrompts();
// Keep this song's description and lyrics as a prompt, named after the song.
$("song-prompt-save").onclick=()=>{
  if(active) savePrompt({caption:active.options.caption,lyrics:active.options.lyrics,name:$("song-title").value},$("song-prompt-save"));
};
// The desktop webview has no HTML5 drag and drop, so the reference slot's drag hint cannot
// be the only way to fill it: this button sets the reference from the song being viewed.
$("song-reference").onclick=()=>{
  if(!active) return;
  setReference({id:active.id,title:$("song-title").value.trim()||active.song?.title||"",seconds:active.options.duration||0});
  $("reference").scrollIntoView({behavior:"smooth",block:"center"});
};
$("song-version").onclick=()=>{ $("song-more").open=false; if(active) newVersion(active.id).catch((e)=>error(e.message)); };
$("song-continue").onclick=()=>{
  $("song-more").open=false;
  if(!active) return;
  continueSong({id:active.id,title:$("song-title").value.trim()||active.song?.title||"",seconds:active.options.duration||0}).catch((e)=>error(e.message));
};
$("song-stems").onclick=()=>{ $("song-more").open=false; if(active) splitStems(active.id); };
$("song-delete").onclick=()=>{ $("song-more").open=false; if(active) deleteSong(active.id); };
$("reuse-inputs").onclick=()=>{
  if(!active) return;
  for(const [key,value] of Object.entries(active.options)) {
    const field=$("form").elements.namedItem(key);
    if(!field) continue;
    if(field.type==="checkbox") field.checked=Boolean(value);
    else if(key==="sampler" && ["euler","euler50"].includes(value)) field.value="euler16";
    else field.value=value??"";
  }
  if(active.options.sampling) fillSampling(active.options.sampling);
  $("form").elements.output.value=!active.options.abc?"audio":active.options.music?"both":"score";
  $("instrumental").checked=!active.options.lyrics;
  $("instrumental").onchange();
  showOutput();
  flash($("reuse-inputs"),"history.reused");
};

function changeState(state) {
  currentState=state;
  $("status").dataset.state=state;
  $("status").textContent=statusText(state);
  const busy=["queued","running","pausing"].includes(state);
  showGenerate();
  $("initialize-model").disabled=busy||!modelReady;
  $("weight-bits").disabled=busy||!modelReady;
  $("pause").disabled=!modelReady||(state!=="paused"&&state!=="running");
  // Pause and Stop are icon buttons: the symbol and the spoken name follow the state.
  const pauseName=t(state==="paused"?"compose.resume":"compose.pause");
  $("pause").dataset.icon=state==="paused"?"play":"pause";
  $("pause").title=pauseName; $("pause").setAttribute("aria-label",pauseName);
  if(active) active.status=state;
  showScoreActions();
  $("stop").disabled=state==="pausing"||(!busy&&state!=="paused");
}

// Plan values as the cards show them: length as m:ss, metre as a fraction (6 is 6/8), key as "G maj", language code in capitals.
function metaText(key,value) {
  const number=Number(value);
  if(key==="duration"&&Number.isFinite(number)) return clock(number);
  if(key==="timesignature"&&Number.isFinite(number)) return number===6?"6/8":`${number}/4`;
  if(key==="language") return String(value).toUpperCase();
  if(key==="keyscale") return String(value).replace(/\s*major$/i," maj").replace(/\s*minor$/i," min");
  return String(value);
}
function setMetadata(metadata) {
  for(const [key,cell] of metadataCells) {
    const value=metadata[key];
    const next=value==null||value===""?"—":metaText(key,value);
    if(cell.textContent!==next) cell.textContent=next;
  }
  // The language model may rewrite the description; show what the song was made from.
  if(metadata.caption) $("song-caption").textContent=metadata.caption;
}
function showLyrics() {
  // An uploaded song's description and lyrics are written by the user, in place.
  const editable=Boolean(active?.options?.upload);
  for(const [id,key] of [["song-caption","song.caption.placeholder"],["song-lyrics","song.lyrics.placeholder"]]) {
    $(id).contentEditable=editable?"plaintext-only":"false";
    $(id).dataset.editable=String(editable);
    $(id).dataset.placeholder=editable?t(key):"";
  }
  if(editable) $("song-caption").textContent=(active.options.caption||"").trim();
  const lyrics=active ? (active.options.lyrics||"").trim() : "";
  $("song-lyrics").textContent=lyrics||(editable?"":active?t("now.no_lyrics"):"");
}
for(const [id,key] of [["song-caption","caption"],["song-lyrics","lyrics"]]) {
  $(id).addEventListener("blur",async()=>{
    if(!active?.options?.upload) return;
    const value=$(id).innerText.trim();
    if(value===(active.options[key]||"").trim()) return;
    try {
      await updateSong(active.id,{[key]:value});
      active.options[key]=value;
      flash($(id).closest("section").querySelector(".copy"),"song.saved");
    } catch(e) { error(e.message); }
  });
}

async function consume(event, version, token) {
  if (event.event==="status") {
    version.status=event.status;
    changeState(event.status);
    // A song that ended or paused before its first window was complete plays what it has.
    if (autoplay&&event.status!=="running"&&player.frontier>0) { autoplay=false; player.toggle(); }
    if (event.status==="complete"||event.status==="stopped") {
      player.finish();
      // The finished song gets its final cover, drawn from its audio.
      api(`/api/sessions/${version.id}`).then((response)=>response.json()).then((saved)=>{
        version.song=saved.song;
        if(active===version) showSong();
      }).catch(()=>{});
    }
    drawTimeline();
  }
  if (event.event==="metadata"||event.event==="metadata_preview") setMetadata(event.metadata);
  if (event.event==="abc") {
    rawABC=event.text.replace(/<\/?a?b?c?$/,"");
    requestScore(rawABC,false,token);
  }
  if (event.event==="abc_final") {
    rawABC=event.text;
    requestScore(rawABC,true,token);
  }
  if (event.event==="stage_end") {
    const label=event.stage==="plan"?t("trace.plan"):t("trace.stage",{stage:event.stage.toUpperCase()});
    trace(label,event.seconds);
    if(Number.isFinite(event.seconds)&&Number.isFinite(event.elapsed)) {
      // The music stage's coordinator elapsed includes queued audio rendering; last_music_elapsed
      // is when the LM actually emitted its last token.
      const elapsed=Number.isFinite(event.last_music_elapsed)?event.last_music_elapsed:event.elapsed;
      timing("lm",label,{...event,elapsed});
    }
    if (event.stage==="abc" && rawABC && ["stop","retained","given","transcribed"].includes(event.reason)) {
      requestScore(rawABC,true,token);
    }
  }
  if (event.event==="cache" && event.stage!=="plan") trace(t("trace.cache",{stage:event.stage.toUpperCase(),hit:event.hit ?? "?",candidate:event.candidate}));
  if (event.event==="dit") {
    const frames=event.model_frames?t("trace.dit.frames",{n:event.model_frames}):"";
    const guidance=event.cfg_scale>1?`, ${(event.guidance || "cfg").toUpperCase()} ${event.cfg_scale}`:"";
    const text=t(event.condition_cache_hit?"trace.dit.text.reused":"trace.dit.text.encoded");
    const label=t("trace.dit",{start:event.start,end:event.end,sampler:event.sampler.toUpperCase(),steps:event.steps});
    trace(label+frames+guidance+text,event.seconds);
    timing("dit",label,event);
  }
  if (event.event==="decoder") {
    const label=t("trace.decoder",{start:event.start,end:event.end});
    trace(label,event.seconds);
    timing("decoder",label,event);
    windowDecoded=true;
  }
  if (event.event==="first_pcm") { firstAudio=event.elapsed; drawTimeline(); }
  if (event.event==="error") error(event.message);
  if (event.event==="warning") trace(serverText(event.message));
  if (event.event==="fork") {
    trace(event.seconds===undefined?t("trace.retake.bar",{seed:event.seed}):t("trace.retake.seconds",{seconds:event.seconds.toFixed(2),seed:event.seed}));
    if (event.seconds!==undefined) {
      player.seek(event.seconds);
      $("cut").value=event.seconds.toFixed(2);
      player.cut=event.seconds;
      player.draw();
      showAudio(player.state,player.position,player.frontier);
    }
  }
  if (event.event==="audio") {
    for(let start=Math.max(event.start,Math.round(player.frontier*48000));start<event.end;start+=480000) {
      const end=Math.min(start+480000,event.end);
      const response=await api(`/api/sessions/${version.id}/pcm?start=${start}&end=${end}&mix=${version.mix}`);
      const values=new Float32Array(await response.arrayBuffer());
      if (token!==epoch) return;
      player.append(start,end,values);
      showAudio(player.state,player.position,player.frontier);
      if(autoplay&&startsPlayback(event,windowDecoded,end===event.end)) { autoplay=false; await player.toggle(); }
    }
    if (!event.retained) mark("audio_playable");
  }
}

async function watch(version, token, cursor=0) {
  try {
    while(token===epoch) {
      const data=await (await api(`/api/sessions/${version.id}/events?since=${cursor}`)).json();
      for(const event of data.events) {
        if(token!==epoch) return;
        await consume(event,version,token);
        cursor=event.seq;
        version.cursor=cursor;
      }
      if (data.events.length<256 && ["complete","paused","stopped","failed"].includes(data.status)) {
        changeState(data.status);
        loadHistory();
        break;
      }
      await new Promise((resolve)=>setTimeout(resolve,data.events.length>=256?0:220));
    }
  } catch(e) {
    if (token===epoch) {
      error(t("error.reconnect",{message:serverText(e.message)}));
      setTimeout(()=>{if(token===epoch) watch(version,token,cursor);},1100);
    }
  }
}

function openVersion(version, fresh=false, dialog=false) {
  if (!versions.has(version.id)) versions.set(version.id,version);
  else Object.assign(versions.get(version.id),version);
  version=versions.get(version.id);
  active=version;
  version.trackLoad=null;
  version.mix=["complete","stopped"].includes(version.status) ? "track" : "preview";
  $("history-list").querySelectorAll("button[data-session]").forEach((button)=>{
    button.setAttribute("aria-current",String(button.dataset.session===version.id));
  });
  const location=new URL(window.location.href);
  location.searchParams.set("session",version.id);
  window.history.replaceState(null,"",location);
  $("download").dataset.session=version.id;
  setDownloadFormat($("download-format").value);
  $("download-box").hidden=false;
  $("seed").textContent=t("now.seed",{seed:version.options.seed});
  $("score-song").textContent=version.song?.title||"";
  $("trace").replaceChildren();
  timeline=[]; firstAudio=undefined; windowDecoded=false;
  drawTimeline();
  setMetadata({});
  $("song-caption").textContent=version.options.caption||"";
  showSong();
  showCollections();
  showLyrics();
  $("abc-source").value="";
  $("sheet-view").replaceChildren();
  sheetTimings=[]; sheetCursor=sheetEvent=undefined;
  $("roll-hint").hidden=false;
  $("play-score").disabled=true;
  $("score-retake").disabled=true;
  $("cut").value=0;
  rawABC="";
  clearTimeout(scoreTimer); scoreTimer=undefined;
  scorePending=undefined;
  player.reset(); score.reset();
  score.batch=version.options.score_batch||4;
  score.cap=version.options.max_duration;
  showAudio("paused",0,0);
  marks=new Set(); waits.audio=waits.abc=0;
  submitted=fresh?performance.now():0;
  changeState(version.status);
  $("reuse-inputs").disabled=false;
  watch(version,++epoch);
  if(dialog) openSongDialog();
}

async function control(action, payload={}) {
  if(!active||(!modelReady&&(action==="resume"||action==="retake"))) return;
  try {
    error("");
    const response=await (await api(`/api/sessions/${active.id}/${action}`,payload)).json();
    if(action==="retake") openVersion(response,true);
    else if(action==="resume") {
      changeState("queued");
      watch(active,++epoch,active.cursor||0);
    }
  } catch(e) { error(e.message); }
}

$("form").addEventListener("submit",(e)=>{
  e.preventDefault();
  // A cover plans the song from the form, then follows the reference song's score; it is as
  // long as that song unless the form asks for another length. Style-only borrows no score.
  if(!reference) { startSong(); return; }
  const extra={};
  if(reference.seconds>0&&!$("form").elements.duration.value) extra.duration=Math.round(reference.seconds*100)/100;
  if(!reference.styleOnly) Object.assign(extra,{score:reference.abc,abc:true,music:true});
  startSong(extra);
});
// Start a new song from the form; `extra` replaces form values (a cover passes its score).
async function startSong(extra={}) {
  // Remote generation runs on a peer's engine — the local model's readiness is irrelevant.
  const node=$("generate-node")?.value||"local";
  if(node==="local"&&!modelReady) return;
  const form=$("form");
  // Cap long requests before the browser checks the rest of the form.
  for (const field of [form.elements.duration, form.elements.max_duration]) {
    if (field.validity.rangeOverflow) field.value = field.max;
  }
  if(!form.reportValidity()) return;
  try {
    error("");
    const values=Object.fromEntries(new FormData(form));
    values.abc=values.output!=="audio";
    values.music=values.output!=="score";
    delete values.output;
    values.workspace=workspace;
    values.streaming=form.elements.streaming.checked;
    Object.assign(values,extra);
    if(node!=="local"){ await startRemote(values,node); return; }
    $("generate").disabled=true;
    // A streamed song starts playing by itself when its first audio arrives; the audio
    // output has to be started here, inside the click.
    autoplay=values.streaming&&values.music;
    if(autoplay) player.initialize().catch(()=>{});
    const before=performance.now();
    const version=await (await api("/api/sessions",values)).json();
    openVersion(version,true);
    submitted=before;
    loadHistory();       // a batch queues further songs; they are listed in the history
  } catch(err) { error(err.message); changeState(active?.status||"idle"); }
}
// Songs per run: the stepper beside Generate.
for(const step of document.querySelectorAll(".count .step")) step.onclick=()=>{
  const field=$("form").elements.batch;
  field.value=Math.min(+field.max,Math.max(+field.min,(+field.value||1)+ +step.dataset.step));
};
$("pause").onclick=()=>control(active?.status==="paused"?"resume":"pause");
$("stop").onclick=()=>control("stop");
// Keep the live stream playing until the listener starts, seeks or replays the finished song.
async function withReplayMix(action) {
  const version = active, token = epoch;
  try {
    if (version?.mix === "preview" && player.finished) {
      if (!version.trackLoad) {
        const frames = Math.round(player.frontier * 48000);
        version.trackLoad = (async () => {
          const chunks = [];
          for (let start = 0; start < frames; start += 480000) {
            const end = Math.min(start + 480000, frames);
            const response = await api(`/api/sessions/${version.id}/pcm?start=${start}&end=${end}&mix=track`);
            const samples = new Float32Array(await response.arrayBuffer());
            if (token !== epoch) return;
            chunks.push({kind:"chunk", start, end, samples});
          }
          player.replaceRecording(chunks);
          version.mix = "track";
        })().finally(() => { if (epoch === token) version.trackLoad = null; });
      }
      await version.trackLoad;
    }
    if (epoch === token) await action();
  } catch (e) {
    if (epoch === token) error(e.message);
  }
}

$("play").onclick=(event)=>{
  if (event.isTrusted && !player.requested) mark("audio_play_requested");
  if (player.requested) player.toggle().catch((e)=>error(e.message));
  else {
    const ready = player.initialize();
    withReplayMix(async () => { await ready; await player.toggle(); });
  }
};
$("replay").onclick=()=>{
  const ready = player.initialize();
  withReplayMix(async () => { await ready; await player.replay(); });
};
$("back-audio").onclick=()=>withReplayMix(()=>player.seek(player.position-10));
$("waveform").onclick=(event)=>{
  const bounds=$("waveform").getBoundingClientRect();
  const duration=player.finished?Math.max(1,player.frontier):Math.max(10,player.frontier);
  const position=(event.clientX-bounds.left)*duration/bounds.width;
  withReplayMix(()=>player.seek(position));
};
$("play-score").onclick=(event)=>{
  if (event.isTrusted && !score.wanted) mark("abc_play_requested");
  score.toggle().catch((e)=>error(e.message));
};
$("seek").onpointerdown=()=>{ seeking=true; };
$("seek").onpointerup=()=>{ seeking=false; };
$("seek").onpointercancel=()=>{ seeking=false; };
$("seek").oninput=(e)=>{
  const position=Number(e.target.value);
  withReplayMix(()=>player.seek(position));
  $("cut").value=(Math.floor(Number(e.target.value)*25/2)*2/25).toFixed(2);
  player.cut=Number($("cut").value);
  player.draw();
};
$("cut").oninput=()=>{
  player.cut=Number($("cut").value);
  player.draw();
};
$("seek-score").oninput=(e)=>score.seek(Number(e.target.value));

function seedForRetake() {
  const value=$("retake-seed").value;
  return value===""?crypto.getRandomValues(new Uint32Array(1))[0] % (2**31-1):Number(value);
}
$("retake").onclick=()=>control("retake",{seconds:Number($("cut").value),seed:seedForRetake()});
$("score-audio").onclick=()=>{
  // A score that is not the song's own writing (edited, imported, or transcribed from audio)
  // makes a new song from the form: a cover. An uploaded song is audio only — no generation
  // cursor stands behind it — so its transcribed score makes a cover too.
  if(score.edited||!active?.options?.abc||active?.options?.upload) {
    startCoverFromScore();
    return;
  }
  // The audio starts by itself; its output has to be started inside this click.
  autoplay=true;
  player.initialize().catch(()=>{});
  control("retake",{abc_prefix:rawABC,seed:active.options.seed,music:true});
};
// Generating from a score is a cover, and a cover needs a description like any cover. When
// the form has none, borrow the song being covered's, close the dialog and focus the field,
// so the button never dies silently behind a validation bubble in a hidden pane.
function startCoverFromScore() {
  const caption=$("form").elements.caption;
  if(!caption.value.trim()) caption.value=(active?.options?.caption||reference?.caption||"").trim();
  $("score-dialog").close();
  $("compose-pane").scrollIntoView({behavior:"smooth",block:"start"});
  caption.focus();
  caption.select();
  startSong({score:score.source,abc:true,music:true});
}
$("score-undo").onclick=()=>score.undo();
$("score-copy").onclick=async()=>{
  try { await navigator.clipboard.writeText(score.source); flash($("score-copy"),"song.copied"); }
  catch(e) { error(e.message); }
};
$("score-download").onclick=()=>{
  if(!score.source) return;
  const text=score.source.endsWith("\n")?score.source:score.source+"\n";
  const blob=new Blob([text],{type:"text/plain"});
  const link=document.createElement("a");
  link.href=URL.createObjectURL(blob);
  link.download=`${(active?.song?.title||"score").replace(/[^\p{L}\p{N}_-]+/gu,"-").slice(0,60)||"score"}.abc`;
  link.click();
  setTimeout(()=>URL.revokeObjectURL(link.href),1000);
};
$("score-retake").onclick=()=>{
  try { control("retake",{abc_prefix:score.retakePrefix(),seed:seedForRetake()}); }
  catch(e) { error(e.message); }
};

document.querySelectorAll(".tabs [data-view]").forEach((tab)=>tab.onclick=()=>{
  view=tab.dataset.view;
  document.querySelectorAll(".tabs [data-view]").forEach((other)=>{
    const selected=other===tab;
    other.setAttribute("aria-selected",String(selected));
    $(other.dataset.view+"-view").hidden=!selected;
  });
  if(view==="sheet") drawSheet();
  if(view==="roll") score.draw();
});
$("import").onclick=()=>$("file").click();
$("file").onchange=async(e)=>{
  try {
    const file=e.target.files[0];
    if(!file) return;
    if(file.size>2_000_000) throw new Error(t("score.too_large"));
    score.update(await file.text(),true,true);
    if(!score.model) throw new Error(t("score.unparsed"));
    document.querySelector(".tabs [data-view=roll]").click();
  } catch(err) { error(err.message); }
};
$("apply-abc").onclick=()=>{
  try { score.update($("abc-source").value,true,true); }
  catch(e) { error(e.message); }
};

// Icons for what the model chip reports: the language model's precision, its core passes,
// and the DiT's audio window.
const MODEL_ICONS={
  precision:'<svg viewBox="0 0 16 16" aria-hidden="true"><rect x="4" y="4" width="8" height="8" rx="1.5"/><path d="M6 1.5v2.5M10 1.5v2.5M6 12v2.5M10 12v2.5M1.5 6H4M1.5 10H4M12 6h2.5M12 10h2.5"/></svg>',
  loop:'<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M13.2 8a5.2 5.2 0 1 1-1.5-3.7"/><path d="M12.4 1.8v2.9H9.5"/></svg>',
  window:'<svg viewBox="0 0 16 16" aria-hidden="true"><path d="M3.5 2.5h-2v11h2M12.5 2.5h2v11h-2"/><path d="M5.5 7v2M8 4.5v7M10.5 6v4"/></svg>',
};
function showModelReadiness(info) {
  lastInfo=info;
  const readiness=info.readiness??"ready";
  modelReady=mode==="live"&&readiness==="ready";
  // What is loaded, as the service reports it: in the bar an icon and a short value each,
  // explained on hover; written out in full in the chip's menu.
  const parts=[], details=[];
  if(info.flash_precision) {
    parts.push(info.flash_precision);
    details.push({icon:"precision",text:info.flash_precision,tip:t("model.tip.precision",{value:info.flash_precision})});
  }
  if(info.loop_depth) {
    parts.push(t("model.loop_depth",{n:info.loop_depth}));
    details.push({icon:"loop",text:`×${info.loop_depth}`,tip:t("model.tip.loop_depth",{n:info.loop_depth})});
  }
  if(info.dit_window_frames) {
    // The DiT works on 25 frames per second of song.
    const seconds=(info.dit_window_frames/25).toLocaleString(language);
    parts.push(t("model.window",{n:info.dit_window_frames}));
    details.push({icon:"window",text:String(info.dit_window_frames),tip:t("model.tip.window",{n:info.dit_window_frames,seconds})});
  }
  $("backend").replaceChildren(...details.map(({icon,text,tip})=>{
    const part=document.createElement("span");
    part.className="model-part";
    part.title=tip;
    part.setAttribute("aria-label",tip);
    part.innerHTML=MODEL_ICONS[icon];
    part.append(text);
    return part;
  }));
  $("model-chip").dataset.state=readiness;
  $("model-state").textContent=t("model."+readiness);
  // In a narrow window the chip is only its lamp: the state is still there on hover.
  $("model-chip").querySelector("summary").title=t("model."+readiness);
  $("model-controls").hidden=!info.can_initialize;
  if(info.sampling_defaults && !samplingDefaults) { samplingDefaults=info.sampling_defaults; fillSampling(samplingDefaults); }
  const guidance=document.querySelector('input[name="cfg_scale"]');
  guidance.disabled=info.audio_backend==="pytorch";
  guidance.closest("label").hidden=guidance.disabled;
  $("wake-models").hidden=readiness!=="cold";
  $("model-readiness").textContent=modelReady?parts.join(t("list.separator")):
    t(({failed:"model.failed.note",cold:"model.cold",profiling:"model.profiling",client:"model.client.note"})[readiness]||"model.warming.note");
  changeState(active?.status||"idle");
  if(info.busy) $("initialize-model").disabled=$("weight-bits").disabled=true;
  $("retake").disabled=!modelReady||!player.frontier;
  $("score-retake").disabled=!modelReady||score.edited||!score.model?.bars;
  showScoreActions();
}

$("initialize-model").onclick=async()=>{
  const bits=Number($("weight-bits").value);
  const expected=bits===16?"BF16":`${bits}-bit`;
  try {
    error("");
    showModelReadiness(await (await api("/api/model/initialize",{weight_bits:bits})).json());
    await waitForModel();
    const info=await (await api("/api/info")).json();
    if(info.flash_precision!==expected) error(t("model.initialize.failed",{precision:info.flash_precision}));
  } catch(e) { error(e.message); }
};

$("wake-models").onclick=async()=>{
  try {
    await api("/api/model/wake", {});
    showModelReadiness(await (await api("/api/info")).json());
    await waitForModel();
  } catch(e) { error(e.message); }
};

setupProfile(api, async () => {
  const info = await (await api("/api/info")).json();
  showModelReadiness(info);
  if (info.readiness === "profiling") void waitForModel();
});

async function waitForModel() {
  while(!modelReady) {
    await new Promise((resolve)=>setTimeout(resolve,1000));
    try {
      const info=await (await api("/api/info")).json();
      showModelReadiness(info);
      if(["cold","failed"].includes(info.readiness)) return;
    } catch {
      $("model-readiness").textContent=t("model.retry.note");
    }
  }
}

async function connectToModel() {
  for (;;) {
    try {
      return await (await api("/api/info")).json();
    } catch {
      $("model-readiness").textContent=t("model.wait.note");
      await new Promise((resolve)=>setTimeout(resolve,1000));
    }
  }
}

// Streaming is about audio; a score alone has nothing to stream.
function showOutput() { $("form").elements.streaming.disabled=$("form").elements.output.value==="score"; }
$("form").querySelectorAll("input[name=output]").forEach((input)=>{ input.onchange=showOutput; });
// Instrumental is an explicit intent: the lyrics field stands down, and a disabled field is
// simply not part of the request.
$("instrumental").onchange=()=>{
  const lyrics=$("form").elements.lyrics;
  lyrics.disabled=$("instrumental").checked;
  if(lyrics.disabled) lyrics.value="";
};

// An icon button's name lives in its tooltip and accessible label, and follows the language.
function labelGlyph(button,key) {
  button.dataset.i18nAttr=`title:${key};aria-label:${key}`;
  button.title=t(key); button.setAttribute("aria-label",t(key));
}

for(const code of languages) {
  const option=document.createElement("option");
  option.value=code;
  option.lang = code;
  option.textContent = languageNames[code];
  $("language").append(option);
}
$("language").value=language;
// The language menu is as wide as the chosen language, not the longest one, so the top bar keeps
// one row. CSS field-sizing does this where the browser has it; elsewhere it is measured here.
function fitLanguageMenu() {
  const menu=$("language");
  if(CSS.supports("field-sizing","content")) return;
  const style=getComputedStyle(menu);
  const probe=document.createElement("span");
  probe.textContent=menu.selectedOptions[0]?.textContent||"";
  probe.style.cssText=`position:absolute;visibility:hidden;white-space:pre;font:${style.font}`;
  document.body.append(probe);
  const edges=["paddingLeft","paddingRight","borderLeftWidth","borderRightWidth"].reduce((sum,key)=>sum+parseFloat(style[key]),0);
  menu.style.width=`${Math.ceil(probe.getBoundingClientRect().width+edges)}px`;
  probe.remove();
}
fitLanguageMenu();
function renderText() {
  applyStatic();
  fitLanguageMenu();
  // Text that depends on state is set by the code that owns the state.
  if(lastInfo) showModelReadiness(lastInfo); else changeState(currentState);
  showAudio(...audioView);
  showScore(score.wanted?"playing":"paused",score.position,score.model?.limit||0);
  drawTimeline();
  showLyrics();
  showCollections();
  showStrength();
  if(mode==="live") loadHistory();
}
$("language").onchange=()=>{ setLanguage($("language").value); renderText(); };
applyStatic();
showAudio(...audioView);
drawTimeline();

// Boot runs once the service answers as live — but the daemon answers before the engine
// publishes its capabilities, so a page opened while the service was starting could take
// the offline branch and never come back: an empty library behind a ready-looking chip.
// Entering live is idempotent and recoverable: until it happens, the retry below re-runs
// it whenever the service turns live.
let liveEntered=false;
async function enterLive(info) {
  if(liveEntered) return;
  liveEntered=true;
  mode="live";
  player.playbackGain=info.playback_gain ?? 1;
  const generate=$("generate");
  if(generate.dataset.liveI18n) {
    generate.dataset.i18n=generate.dataset.liveI18n;
    delete generate.dataset.liveI18n;
  }
  applyStatic();
  showModelReadiness(info);
  if(info.flash_precision) $("weight-bits").value=info.flash_precision==="BF16"?"16":info.flash_precision.split("-")[0];
  setMetadata({});
  await loadLibrary();
  loadHistory();
  if(["warming","profiling"].includes(info.readiness)) void waitForModel();
  const session=new URLSearchParams(window.location.search).get("session");
  if(session && /^[0-9a-f]{32}$/.test(session)) {
    const version=await (await api(`/api/sessions/${session}`)).json();
    openVersion(version);
  }
}
// While the page is not live, keep asking: the service may still be starting, and its
// first answer can predate the engine's capabilities.
function retryLive() {
  const timer=setInterval(async()=>{
    let info;
    try { info=await (await api("/api/info")).json(); } catch { return; }
    if(info.mode!=="live") return;
    clearInterval(timer);
    try { await enterLive(info); }
    catch(failure) { error(failure.message); liveEntered=false; retryLive(); }
  },3000);
}
try {
  const info=await connectToModel();
  mode=info.mode;
  if(mode!=="live") { $("model-chip").dataset.state="offline"; $("model-state").textContent=t("model.offline"); }
  if(mode==="live") {
    await enterLive(info);
  } else {
    // Retire the original local preview address without touching its sessions.
    if (window.location.hostname === "127.0.0.1" && window.location.port === "18765") {
      window.location.replace("http://127.0.0.1:18768/");
    }
    $("model-readiness").textContent=t("model.offline.note");
    const generate=$("generate");
    generate.dataset.liveI18n=generate.dataset.i18n;
    generate.dataset.i18n="model.offline.button";
    generate.textContent=t("model.offline.button");
    error(t("model.offline.note"));
    retryLive();
  }
} catch(e) {
  liveEntered=false;
  $("model-readiness").textContent=t("model.none.note");
  error(e.message);
  retryLive();
}

// Download format: FLAC unless the listener picked another one before.
function setDownloadFormat(format){
  $("download-format").value=format;
  if ($("download").dataset.session) $("download").href=`/api/sessions/${$("download").dataset.session}/${format}`;
}
$("download-format").addEventListener("change",(event)=>{
  try { localStorage.setItem("download-format",event.target.value); } catch (error) {}
  setDownloadFormat(event.target.value);
});
{
  let saved=null;
  try { saved=localStorage.getItem("download-format"); } catch (error) {}
  setDownloadFormat(["flac","mp3","wav"].includes(saved) ? saved : "flac");
}


// Covers. A song's score is its own, or SheetSage2's (installed by the user) for uploaded
// and audio-only songs; a cover is a new song that follows it.
let afterInstall=null;      // what to do once SheetSage2 has been installed
function showCover(state) {
  if(state.folder&&!$("cover-folder").value) $("cover-folder").value=state.folder;
  $("cover-setup-note").textContent=state.ready?"":state.error?serverText(state.error):"";
}
function askInstall(then) {
  afterInstall=then;
  api("/api/cover").then((response)=>response.json()).then(showCover).catch(()=>{});
  $("cover-install").showModal();
}
$("cover-close").onclick=()=>{ afterInstall=null; $("cover-install").close(); };
$("cover-check").onclick=async()=>{
  const folder=$("cover-folder").value.trim();
  if(!folder) return;
  $("cover-check").disabled=true;
  $("cover-setup-note").textContent=t("cover.setup.checking");
  try {
    const state=await (await api("/api/cover/setup",{folder})).json();
    showCover(state);
    if(state.ready) {
      $("cover-install").close();
      const then=afterInstall;
      afterInstall=null;
      if(then) then();
    }
  } catch(e) { $("cover-setup-note").textContent=serverText(e.message); }
  finally { $("cover-check").disabled=false; }
};
// The score of a library song, transcribed by SheetSage2 if it has none. Resolves to null when
// SheetSage2 still has to be installed: the action runs again after the install.
async function songScore(id, retry, melody=false) {
  const response=await fetch(`/api/sessions/${id}/score`,{method:"POST",headers:{"Content-Type":"application/json"},body:JSON.stringify({melody_only:melody})});
  const body=await response.json().catch(()=>({}));
  if(response.status===409&&body.install) { error(""); askInstall(retry); return null; }
  if(!response.ok) throw new Error(body.error||t("error.request",{status:response.status}));
  return body;
}
// "Cover" on the current song: show its score, transcribing it first when it has none.
async function showSongScore() {
  if(!active) return;
  const id=active.id;
  $("song-score").disabled=true;
  error(t("cover.transcribing"));
  try {
    const result=await songScore(id,showSongScore);
    if(!result||active?.id!==id) return;
    rawABC=result.abc;
    score.update(result.abc,true,false);
    openScoreDialog();
    error(t(result.source==="song"?"cover.own":"cover.ready",{took:result.transcribe_seconds}));
  } catch(e) { error(e.message); }
  finally { showScoreActions(); }
}
$("song-score").onclick=showSongScore;

// The reference slot in Create: drop a library song on it.
function showReference() {
  const slot=$("reference");
  slot.dataset.filled=String(Boolean(reference));
  $("reference-picker").hidden=true;
  $("reference-clear").hidden=!reference;
  $("reference-score-row").hidden=!reference?.abc;
  // Cover-process controls stay visible; the strength slider dims until a reference exists.
  $("cover-strength").classList.toggle("idle",!reference);
  if(reference) $("reference-name").textContent=reference.title;
  else applyStatic(slot);
  if(!reference) $("reference-note").textContent="";
  showGenerate();
}
// Every library song for the reference picker, first page first.
async function librarySessions(){
  const rows=[];
  for(let offset=0;;offset+=20){
    const page=await (await api(`/api/sessions?offset=${offset}`)).json();
    rows.push(...(page.sessions||[]));
    if(!page.more||offset>=180) break;
  }
  return rows;
}
// Drag cannot be the only way in: WebKit webviews drop custom drag types from the session,
// and touch or keyboard cannot drag at all. Clicking the empty slot lists the library.
async function pickReference(){
  const picker=$("reference-picker");
  if(!picker.hidden){ picker.hidden=true; return; }
  let rows;
  try { rows=await librarySessions(); }
  catch(e){ error(e.message); return; }
  if(!rows.length) return;
  picker.textContent="";
  for(const row of rows){
    const button=document.createElement("button");
    button.type="button";
    button.textContent=`${row.title} · ${clock(row.seconds)}`;
    button.onclick=()=>{ picker.hidden=true; setReference(row); };
    picker.append(button);
  }
  picker.hidden=false;
}
$("reference").addEventListener("click",(e)=>{
  if(reference||e.target.closest("button")) return;
  pickReference();
});
document.addEventListener("click",(e)=>{
  const picker=$("reference-picker");
  if(picker&&!picker.hidden&&!e.target.closest("#reference")) picker.hidden=true;
});
const STRENGTHS=["literal","melody","style"];
const coverStrength=()=>STRENGTHS[Math.min(2,Math.max(0,Number($("strength-range").value)||0))];
function showStrength() {
  const value=Math.min(2,Math.max(0,Number($("strength-range").value)||0));
  $("strength-name").textContent=t(`cover.strength.${STRENGTHS[value]}.short`);
  document.querySelectorAll(".strength-stops button").forEach((button)=>button.setAttribute("aria-pressed",String(Number(button.dataset.strength)===value)));
}
// The same melody usually carries the same words: bring the song's lyrics along when the
// form has none yet.
async function bringLyrics(song) {
  const lyrics=$("form").elements.lyrics;
  if(lyrics.disabled||lyrics.value.trim()) return;
  const details=await api(`/api/sessions/${song.id}`).then((response)=>response.json()).catch(()=>null);
  if(details?.options?.lyrics) lyrics.value=details.options.lyrics;
}
async function setReference(song) {
  reference={...song,abc:""};
  showReference();
  const strength=coverStrength();
  if(strength==="style") {
    // Style-only borrows the feel of the song, not its score: lyrics and length still come along.
    reference.styleOnly=true;
    await bringLyrics(song);
    if(reference?.id!==song.id) return;
    $("reference-note").textContent=t("reference.style",{seconds:Math.round(song.seconds||0)});
    showGenerate();
    return;
  }
  $("reference-note").textContent=t("cover.transcribing");
  try {
    const result=await songScore(song.id,()=>setReference(song),strength==="melody");
    if(reference?.id!==song.id) return;
    if(!result) { reference=null; showReference(); return; }
    reference.abc=result.abc;
    reference.seconds=result.seconds;
    showReference();   // the slot now offers the transcribed score
    await bringLyrics(song);
    $("reference-note").textContent=t("reference.ready",{seconds:Math.round(result.seconds)});
  } catch(e) {
    // Clear the slot first: clearing it also clears its note, which has to show the error.
    reference=null;
    showReference();
    $("reference-note").textContent=serverText(e.message);
  }
  showGenerate();
}
// Changing the strength re-reads the reference: melody asks SheetSage2 for the two melody
// lines, literal for the full transcription, style drops the score entirely. The slider
// commits on release, so dragging never starts a transcription.
const strengthChanged=()=>{ if(reference) setReference({id:reference.id,title:reference.title,seconds:reference.seconds||0}); };
$("strength-range").oninput=showStrength;
$("strength-range").onchange=strengthChanged;
for(const button of document.querySelectorAll(".strength-stops button")) {
  button.onclick=()=>{ $("strength-range").value=button.dataset.strength; showStrength(); strengthChanged(); };
}
showStrength();
$("reference-clear").onclick=()=>{ reference=null; showReference(); };
// The reference's transcribed score, on demand: open it in the score dialog.
$("reference-score").onclick=()=>{
  if(!reference?.abc) return;
  rawABC=reference.abc;
  score.update(reference.abc,true,false);
  $("score-song").textContent=reference.title||"";
  openScoreDialog();
};
$("reference").addEventListener("dragover",(e)=>{
  // Some WebKit versions lose the custom type from the drag session while keeping
  // text/plain; accept either and let the drop handler verify what it actually got.
  const types=e.dataTransfer.types;
  if(!types.includes(SONG_TYPE)&&!types.includes("text/plain")) return;
  e.preventDefault();
  $("reference").dataset.over="true";
});
$("reference").addEventListener("dragleave",()=>{ delete $("reference").dataset.over; });
$("reference").addEventListener("drop",async(e)=>{
  delete $("reference").dataset.over;
  const data=e.dataTransfer.getData(SONG_TYPE);
  if(data){ e.preventDefault(); setReference(JSON.parse(data)); return; }
  // A WebKit session that lost the custom type still carries the text/plain title the
  // drag wrote; find that song in the library instead.
  const title=e.dataTransfer.getData("text/plain");
  if(!title) return;
  e.preventDefault();
  try {
    const row=(await librarySessions()).find((item)=>item.title===title);
    if(row) setReference(row);
  } catch(err){ error(err.message); }
});

// Upload a song into the library.
$("upload-song").onclick=()=>$("upload-file").click();
$("upload-file").onchange=async(e)=>{
  const file=e.target.files[0];
  e.target.value="";
  if(!file) return;
  $("upload-song").disabled=true;
  $("history-status").textContent=t("library.uploading",{name:file.name});
  try {
    const response=await fetch("/api/library/upload",{method:"POST",body:file,headers:{
      "Content-Type":file.type||"application/octet-stream","X-Filename":encodeURIComponent(file.name),
      "X-Workspace":encodeURIComponent(workspace||"default")}});
    if(!response.ok) throw new Error((await response.json().catch(()=>({}))).error||t("error.request",{status:response.status}));
    const version=await response.json();
    $("history-status").textContent="";
    loadHistory();
    autoplay=false;
    openVersion(version);
  } catch(err) { $("history-status").textContent=serverText(err.message); }
  finally { $("upload-song").disabled=false; }
};

// The song and the score live in dialogs over the two panes; the top bar opens them, and the
// pane buttons scroll to a pane where the window is too narrow to show both at once.
function openSongDialog() {
  const dialog=$("song-dialog");
  if(!dialog.open) dialog.showModal();
  if(view==="roll") score.draw();
  if(view==="sheet") drawSheet();
}
// The score opens on demand: the cover flow, the song view's Cover button or the top bar.
function openScoreDialog() {
  const dialog=$("score-dialog");
  if(!dialog.open) dialog.showModal();
  if(view==="roll") score.draw();
  if(view==="sheet") drawSheet();
}
$("song-dialog-close").onclick=()=>$("song-dialog").close();
$("score-dialog-close").onclick=()=>$("score-dialog").close();
for(const button of document.querySelectorAll(".nav-action")) {
  button.onclick=()=>{
    if(button.dataset.panel) $(button.dataset.panel+"-pane").scrollIntoView({behavior:"smooth",block:"start"});
    else $(button.dataset.dialog).showModal();
  };
}

// Settings: how the models run, where they are read from and where generated audio is
// kept. Saving restarts the service with them; the page reloads once it answers again.
const LAUNCH_SWITCHES=["low_vram","split_vocab","decoder_half"];
let launchPlan=null;
const launchMode=()=>document.querySelector('input[name="launch-mode"]:checked')?.value;
// On Apple silicon only streamed or staged is chosen; the precision has its own switch.
const launchMlx=()=>launchPlan?.recommended?.runtime==="mlx";
const fillLaunch=(choices)=>{
  if (choices.precision) $("launch-precision").value=choices.precision;
  $("launch-staged").value=String(Boolean(choices.staged));
  LAUNCH_SWITCHES.forEach((name)=>{ $(`launch-${name}`).checked=Boolean(choices[name]); });
};
const showLaunchMode=()=>{
  const manual=launchMode()==="manual";
  // The recommendation is shown, greyed, while it is the one in use.
  if (!manual && launchPlan) fillLaunch(launchPlan.recommended);
  $("launch-manual").disabled=!manual;
};
const showLaunch=(found)=>{
  launchPlan=found;
  const depth=$("launch-loop-depth");
  depth.value=String(found.loop_depth ?? 2);
  depth.disabled=["cli","env"].includes(found.loop_depth_source);
  // The audio window is this node's own choice; only a launch flag overrides it.
  const windowSelect=$("launch-fixed-window");
  windowSelect.value=String(found.fixed_window ?? true);
  windowSelect.disabled=["cli"].includes(found.fixed_window_source);
  $("launch-settings").hidden=false;
  // Depth still applies to runtimes without a hardware recommendation.
  if (!found.recommended || found.mode==="off") {
    document.querySelectorAll('input[name="launch-mode"]').forEach((input)=>{ input.closest("label").hidden=true; });
    $("launch-manual").hidden=true;
    return;
  }
  const plan=found.recommended;
  const gpu=found.hardware?.gpus?.[0];
  $("launch-device").textContent=gpu ? `${gpu.name} · ${(gpu.total_bytes/2**30).toFixed(1)} GiB` : "";
  const mlx=launchMlx();
  const parts=[...(mlx?[]:[plan.precision.toUpperCase()]),t(plan.staged?"settings.staged.short":"settings.streamed.short"),
    ...LAUNCH_SWITCHES.filter((name)=>plan[name]).map((name)=>t(`settings.${name}.short`))];
  $("launch-precision").closest("label").hidden=mlx;
  LAUNCH_SWITCHES.forEach((name)=>{ $(`launch-${name}`).closest("label").hidden=mlx; });
  // Where the precision lives on this runtime, so the dialog never looks like it hides it.
  $("launch-mlx-note").hidden=!mlx;
  $("launch-recommended").textContent=parts.join(" · ");
  const manual=found.mode==="manual";
  document.querySelector(`input[name="launch-mode"][value="${manual?"manual":"auto"}"]`).checked=true;
  fillLaunch(manual ? {...plan,...found.applied} : plan);
  showLaunchMode();
};
const launchChoices=()=>{
  if (!launchPlan) return undefined;
  const select=$("launch-loop-depth");
  const depth=select.disabled ? launchPlan.saved?.loop_depth : Number(select.value);
  const windowSelect=$("launch-fixed-window");
  const fixedWindow=windowSelect.disabled ? launchPlan.saved?.fixed_window : windowSelect.value==="true";
  if (!launchPlan.recommended || launchPlan.mode==="off") {
    return {...launchPlan.saved,mode:launchPlan.mode,loop_depth:depth,fixed_window:fixedWindow};
  }
  if (launchMode()!=="manual") return {mode:"auto",loop_depth:depth,fixed_window:fixedWindow};
  if (launchMlx()) return {mode:"manual",loop_depth:depth,staged:$("launch-staged").value==="true",fixed_window:fixedWindow};
  return {mode:"manual",loop_depth:depth,precision:$("launch-precision").value,staged:$("launch-staged").value==="true",fixed_window:fixedWindow,
    ...Object.fromEntries(LAUNCH_SWITCHES.map((name)=>[name,$(`launch-${name}`).checked]))};
};
document.querySelectorAll('input[name="launch-mode"]').forEach((input)=>{ input.onchange=showLaunchMode; });
// The desktop client opens the page with ?client=desktop; only there is there a tray.
if (new URLSearchParams(location.search).get("client")==="desktop") {
  api("/api/desktop").then((response)=>response.json()).then((desktop)=>{
    $("close-to-tray").checked=Boolean(desktop.close_to_tray);
    $("desktop-settings").hidden=false;
  }).catch(()=>{});
  // Saved at once: it changes only what closing the window does, not the service.
  $("close-to-tray").onchange=async(event)=>{
    try { await api("/api/desktop",{close_to_tray:event.target.checked}); }
    catch (failure) { event.target.checked=!event.target.checked; $("directories-note").textContent=serverText(failure.message); }
  };
}
$("settings-close").onclick=()=>$("settings-dialog").close();

// ── LAN: nearby nodes, pairing, model copying, remote generation ─────────────
// Discovery is passive: the strip lists what the presence beacon hears. Every action
// (copying models, generating on a peer) is user-initiated and token-authenticated;
// seeing a peer grants nothing by itself.
let peersById={};
let peerTokens={};
let currentPeer=null;
let modelsPeer=null;
let modelsSelected=new Set();
let copyTimer=null;
let remoteTimer=null;
// Client-only mode: this Mac keeps the app and library; generation runs on the node.
let clientOnly=false;
let clientNode=null;

const peerSource=(peer)=>peer.source||`http://${peer.address}:${peer.port||23765}`;
const gib=(bytes)=>bytes>=1024**3?`${Math.round(bytes/1024**3)} GiB`:bytes>=1024**2?`${Math.round(bytes/1024**2)} MiB`:`${bytes} B`;

async function loadPeerTokens(){
  try{ peerTokens=(await (await api("/api/peers")).json())||{}; }catch{ peerTokens={}; }
}

function nearbyChip(peer){
  const chip=document.createElement("button");
  chip.type="button";
  chip.className="nearby-chip";
  chip.append(document.createTextNode(peer.name||peer.id.slice(0,8)));
  const facts=[];
  if(peer.mem_gib) facts.push(`${peer.mem_gib} GiB`);
  if(peer.lan) facts.push("LAN");
  if(facts.length){
    const small=document.createElement("small");
    small.textContent=facts.join(" · ");
    chip.append(small);
  }
  chip.onclick=()=>openPeerDialog(peer);
  return chip;
}

async function refreshNearby(){
  let info;
  try{ info=await (await api("/api/nearby")).json(); }catch{ return; }
  const strip=$("nearby");
  const heard=info.peers||[];
  strip.hidden=!info.enabled&&!heard.length;
  if(!info.enabled){
    // The beacon could not start here — say so instead of hiding the fact that the
    // feature exists; the manual path (setup) and settings still apply.
    $("nearby-chips").replaceChildren();
    const hint=document.createElement("span");
    hint.textContent=t("nearby.off");
    $("nearby-chips").append(hint);
    return;
  }
  peersById={};
  for(const peer of info.peers||[]) peersById[peer.id]=peer;
  const chips=$("nearby-chips");
  chips.replaceChildren();
  if(info.node){
    const self=document.createElement("span");
    self.className="nearby-chip self";
    self.textContent=info.node.name||t("nearby.this_node");
    chips.append(self);
  }
  const peers=info.peers||[];
  if(!peers.length){
    const none=document.createElement("span");
    none.textContent=t("nearby.none");
    chips.append(none);
  }
  for(const peer of peers) chips.append(nearbyChip(peer));
  renderGenerateNodes();
}

function renderGenerateNodes(){
  const select=$("generate-node");
  const chosen=select.value;
  select.replaceChildren();
  const local=document.createElement("option");
  local.value="local";
  // Client-only: generating here is off — the models live on the paired node.
  local.textContent=clientOnly?t("compose.node_local_off"):t("nearby.this_node");
  if(clientOnly) local.disabled=true;
  select.append(local);
  for(const peer of Object.values(peersById)){
    if(!peer.lan) continue;
    const option=document.createElement("option");
    option.value=peer.id;
    option.textContent=peer.name||peer.id.slice(0,8);
    select.append(option);
  }
  const clientValue=clientOnly&&clientNode?(clientNode.id||clientNode.source):"";
  if(clientValue&&![...select.options].some((option)=>option.value===clientValue)){
    const option=document.createElement("option");
    option.value=clientValue;
    option.textContent=clientNode.name||clientNode.source;
    select.append(option);
  }
  if([...select.options].some((option)=>option.value===chosen)) select.value=chosen;
  else if(clientValue) select.value=clientValue;
}

function openPeerDialog(peer){
  currentPeer=peer;
  $("peer-summary").textContent=peer.name||peer.id;
  $("peer-address").textContent=peer.address||"—";
  $("peer-port").textContent=peer.port?String(peer.port):"—";
  $("peer-memory").textContent=peer.mem_gib?`${peer.mem_gib} GiB`:"—";
  $("peer-version").textContent=peer.ver||"—";
  $("peer-lan-note").hidden=Boolean(peer.lan);
  $("peer-note").hidden=true;
  const paired=Boolean(peerTokens[peer.id]&&peerTokens[peer.id].token);
  $("peer-paired").hidden=!paired;
  $("peer-token").value="";
  const ready=Boolean(peer.lan&&paired);
  $("peer-models").disabled=!ready;
  $("peer-generate").disabled=!ready;
  $("peer-models").title=ready?"":(peer.lan?t("peer.needs_pair"):t("peer.lan_off"));
  $("peer-generate").title=$("peer-models").title;
  $("peer-dialog").showModal();
}

$("peer-close").onclick=()=>$("peer-dialog").close();
$("peer-pair-save").onclick=async()=>{
  if(!currentPeer) return;
  const token=$("peer-token").value.trim();
  if(!token) return;
  try{
    await api("/api/peers",{id:currentPeer.id,token,name:currentPeer.name||""});
    await loadPeerTokens();
    $("peer-paired").hidden=false;
    $("peer-token").value="";
    $("peer-models").disabled=!currentPeer.lan;
    $("peer-generate").disabled=!currentPeer.lan;
    $("peer-models").title="";
    $("peer-generate").title="";
  }catch(failure){
    $("peer-note").hidden=false;
    $("peer-note").textContent=serverText(failure.message);
  }
};
$("peer-models").onclick=()=>{ if(currentPeer) openModelsDialog(currentPeer); };
$("peer-generate").onclick=()=>{
  if(!currentPeer) return;
  $("peer-dialog").close();
  $("generate-node").value=currentPeer.id;
  $("compose-pane").scrollIntoView({behavior:"smooth",block:"start"});
  startSong().catch((failure)=>error(failure.message));
};

function openModelsDialog(peer){
  modelsPeer=peer;
  modelsSelected=new Set();
  $("models-summary").textContent=peer.name||peer.address||"";
  $("models-progress").hidden=true;
  $("models-copy").disabled=true;
  const list=$("models-list");
  list.replaceChildren();
  const loading=document.createElement("p");
  loading.className="hint";
  loading.textContent=t("models.loading");
  list.append(loading);
  $("models-dialog").showModal();
  api("/api/models/peer",{source:peerSource(peer),token:(peerTokens[peer.id]||{}).token||""})
    .then((response)=>response.json())
    .then(renderModelsCatalog)
    .catch((failure)=>{
      list.replaceChildren();
      const note=document.createElement("p");
      note.className="hint";
      note.textContent=serverText(failure.message);
      list.append(note);
    });
}

function renderModelsCatalog(catalog){
  const list=$("models-list");
  list.replaceChildren();
  modelsSelected=new Set();
  $("models-copy").disabled=true;
  const roots=catalog.roots||[];
  if(!roots.length){
    const empty=document.createElement("p");
    empty.className="hint";
    empty.textContent=t("models.empty");
    list.append(empty);
    return;
  }
  for(const root of roots){
    const heading=document.createElement("h4");
    heading.textContent=root.kind==="hf"?"Hugging Face":root.kind==="models"?"ACE Music":root.path;
    list.append(heading);
    for(const item of root.items||[]){
      // The copy endpoint takes {root, item, revision, files}; the catalog calls the
      // item "name" and keeps the root at the root level — map between the shapes.
      const selection={root:root.kind,item:item.name,revision:item.revision??null,files:item.files||[]};
      const row=document.createElement("label");
      row.className="models-item";
      const box=document.createElement("input");
      box.type="checkbox";
      box.onchange=()=>{
        if(box.checked) modelsSelected.add(selection); else modelsSelected.delete(selection);
        $("models-copy").disabled=modelsSelected.size===0||copyTimer!==null;
      };
      const name=document.createElement("span");
      name.textContent=item.name;
      const meta=document.createElement("small");
      meta.textContent=`${t("models.file_count",{files:(item.files||[]).length})} · ${gib(item.bytes||0)}`;
      row.append(box,name,meta);
      list.append(row);
    }
  }
}

$("models-close").onclick=()=>$("models-dialog").close();
$("models-copy").onclick=async()=>{
  if(!modelsPeer||modelsSelected.size===0) return;
  const items=[...modelsSelected];
  try{
    await api("/api/models/copy",{source:peerSource(modelsPeer),token:(peerTokens[modelsPeer.id]||{}).token||"",items});
    $("models-copy").disabled=true;
    $("models-progress").hidden=false;
    $("models-errors").replaceChildren();
    if(copyTimer) clearInterval(copyTimer);
    copyTimer=setInterval(pollCopy,1500);
    pollCopy();
  }catch(failure){ $("models-summary").textContent=serverText(failure.message); }
};

async function pollCopy(){
  let state;
  try{ state=await (await api("/api/models/copy")).json(); }catch{ return; }
  const ratio=state.total_bytes?Math.min(1,state.done_bytes/state.total_bytes):0;
  $("models-bar-fill").style.width=`${Math.round(ratio*100)}%`;
  const errors=(state.errors||[]).length;
  $("models-progress-text").textContent=state.running
    ?`${t("models.copying")} ${state.done_files}/${state.total_files}${state.current?` — ${state.current}`:""}`
    :`${t("models.done",{files:state.done_files})}${errors?` · ${t("models.failed_count",{errors})}`:""}`;
  if(!state.running){
    clearInterval(copyTimer);
    copyTimer=null;
    modelsSelected=new Set();
    for(const box of $("models-list").querySelectorAll("input[type=checkbox]")) box.checked=false;
    $("models-copy").disabled=true;
    // The reasons, not just the count: a failed copy is only fixable when you can
    // read why.
    const box=$("models-errors");
    box.replaceChildren();
    for(const message of (state.errors||[]).slice(0,10)){
      const li=document.createElement("li");
      li.textContent=message;
      box.append(li);
    }
    const rest=(state.errors||[]).length-10;
    if(rest>0){
      const li=document.createElement("li");
      li.textContent=t("models.more_errors",{count:rest});
      box.append(li);
    }
  }
}

async function startRemote(values,node){
  // The configured client node routes like any peer; its token came with the setup.
  const client=(clientNode&&(node===clientNode.id||node===clientNode.source))?clientNode:null;
  const peer=peersById[node]||client;
  const token=(peer&&peer.token)||(peerTokens[peer&&peer.id]||peerTokens[node]||{}).token||"";
  if(!peer||!peer.lan||!token){ error(t("peer.needs_pair")); return; }
  try{
    error("");
    $("generate").disabled=true;
    $("remote-status").hidden=false;
    $("remote-status").textContent=t("remote.phase.submitting");
    await api("/api/remote/generate",{source:peerSource(peer),token,...values});
    pollRemote();
  }catch(failure){
    error(failure.message);
    $("generate").disabled=false;
    $("remote-status").hidden=true;
  }
}

function pollRemote(){
  if(remoteTimer) clearInterval(remoteTimer);
  const tick=async()=>{
    let state;
    try{ state=await (await api("/api/remote/generate")).json(); }catch{ return; }
    const phase=state.phase||"";
    const label=phase==="done"?t("remote.phase.done"):phase==="failed"?t("remote.phase.failed"):(t(`remote.phase.${phase}`)||phase);
    $("remote-status").hidden=false;
    $("remote-status").textContent=state.error?`${label} — ${state.error}`:label;
    if(!state.running){
      clearInterval(remoteTimer);
      remoteTimer=null;
      $("generate").disabled=false;
      if(state.phase==="done") loadHistory();
    }
  };
  remoteTimer=setInterval(tick,2000);
  tick();
}

// The LAN listener changes the bind address at startup, so toggling it restarts the
// service — the same wait-and-reload flow the directories save uses.
api("/api/lan").then((response)=>response.json()).then((lan)=>{
  $("lan-listen").checked=Boolean(lan.listen);
  if(lan.token){ $("lan-token").value=lan.token; $("lan-token-row").hidden=false; }
  $("lan-settings").hidden=false;
}).catch(()=>{});
$("lan-listen").onchange=async(event)=>{
  try{
    const reply=await (await api("/api/lan",{listen:event.target.checked})).json();
    if(reply.token){ $("lan-token").value=reply.token; $("lan-token-row").hidden=false; }
    if(reply.restarting){
      $("directories-note").textContent=t("settings.restarting");
      const wait=setInterval(async()=>{
        const answer=await fetch("/api/lan").catch(()=>null);
        if(answer&&answer.ok){ clearInterval(wait); window.location.reload(); }
      },1500);
    }
  }catch(failure){
    event.target.checked=!event.target.checked;
    $("directories-note").textContent=serverText(failure.message);
  }
};
$("lan-token-copy").onclick=async()=>{
  await navigator.clipboard.writeText($("lan-token").value);
  flash($("lan-token-copy"),"settings.lan_copied");
};

// Nodes named by address: a hostname or IP is enough, the default port implied.
async function loadManualPeers(){
  let list;
  try{ list=await (await api("/api/lan/peers")).json(); }catch{ list=[]; }
  const box=$("lan-manual-list");
  box.replaceChildren();
  for(const peer of list||[]){
    const row=document.createElement("div");
    row.className="lan-manual-row";
    const text=document.createElement("span");
    text.textContent=peer.name?`${peer.name} — ${peer.address}:${peer.port}`:`${peer.address}:${peer.port}`;
    const remove=document.createElement("button");
    remove.type="button";
    remove.className="quiet";
    remove.textContent=t("settings.lan_manual_remove");
    remove.onclick=async()=>{
      try{ await api("/api/lan/peers",{op:"remove",address:peer.address,port:peer.port}); }
      catch(failure){ error(failure.message); }
      loadManualPeers(); refreshNearby();
    };
    row.append(text,remove);
    box.append(row);
  }
}
$("lan-manual-add").onclick=async()=>{
  const address=$("lan-manual-address").value.trim();
  if(!address) return;
  try{ await api("/api/lan/peers",{op:"add",address}); $("lan-manual-address").value=""; }
  catch(failure){ error(failure.message); }
  loadManualPeers(); refreshNearby();
};
loadManualPeers();

// Client-only mode: settings-backed; generation routes to the paired node and the
// local option is off. Turning it off returns this Mac to local generation.
async function loadClientMode(){
  let client;
  try{ client=await (await api("/api/client")).json(); }catch{ return; }
  clientOnly=Boolean(client.only);
  clientNode=client.node&&client.node.source?client.node:null;
  if(clientNode){
    try{
      const url=new URL(clientNode.source);
      clientNode.address=url.hostname;
      clientNode.port=Number(url.port)||(url.protocol==="https:"?443:23765);
    }catch{ clientNode.address=""; clientNode.port=23765; }
  }
  renderGenerateNodes();
  showClientStatus();
  // The chip and the Generate button speak client-only as soon as the mode is known.
  if(lastInfo) showModelReadiness(lastInfo);
}
function showClientStatus(){
  const note=$("client-mode-note");
  if(note){
    note.textContent=clientOnly
      ?t("settings.client_status_only",{name:(clientNode&&(clientNode.name||clientNode.source))||""})
      :t("settings.client_status_local");
  }
  const exit=$("client-exit");
  if(exit) exit.hidden=!clientOnly;
}
$("client-exit").onclick=async()=>{
  try{
    await api("/api/client",{only:false});
    clientOnly=false; clientNode=null;
    renderGenerateNodes(); showClientStatus();
  }catch(failure){ error(failure.message); }
};
loadClientMode();

// Init: pairing tokens, the first nearby sweep, and a remote run still in flight.
loadPeerTokens();
refreshNearby();
setInterval(refreshNearby,5000);
api("/api/remote/generate").then((response)=>response.json()).then((state)=>{
  if(state.running){ $("remote-status").hidden=false; pollRemote(); }
}).catch(()=>{});

// The chip must never lie by staleness: readiness is polled slowly and forever, so
// a missed transition — a service restart mid-warmup, a lid closed at the wrong
// moment — heals itself instead of freezing the page on an old state.
setInterval(async()=>{
  if(document.visibilityState!=="visible") return;
  try{
    const info=await (await api("/api/info")).json();
    mode=info.mode||mode;
    showModelReadiness(info);
  }catch{ /* the next tick tries again */ }
},5000);
api("/api/settings").then((response)=>response.json()).then((directories)=>{
  $("models-directory").value=directories.models;
  $("audio-directory").value=directories.audio;
  $("tools-directory").value=directories.tools||"";
  $("directories").hidden=false;
}).catch((failure)=>{
  // The tunnel serves generation and model status. Settings belong to its upstream service.
  if (failure.status===404) {
    const note=$("directories-note");
    note.dataset.i18n="settings.upstream";
    note.textContent=t("settings.upstream");
    $("save-directories").disabled=true;
  }
});
// The stem tools folder is read by the engine on every split; saving it never restarts.
$("tools-directory").onchange=async()=>{
  try {
    await api("/api/tools",{tools:$("tools-directory").value.trim()});
    $("directories-note").textContent=t("settings.tools.saved");
  } catch(failure) { $("directories-note").textContent=serverText(failure.message); }
};
api("/api/launch").then((response)=>response.json()).then(showLaunch).catch(()=>{});
$("save-directories").onclick=async()=>{
  try {
    await api("/api/settings",{models:$("models-directory").value.trim(),audio:$("audio-directory").value.trim(),launch:launchChoices()});
  } catch (failure) {
    $("directories-note").textContent=serverText(failure.message);
    return;
  }
  $("save-directories").disabled=true;
  $("directories-note").textContent=t("settings.restarting");
  const wait=setInterval(async()=>{
    const answer=await fetch("/api/settings").catch(()=>null);
    if (answer?.ok && (await answer.json()).models) { clearInterval(wait); window.location.reload(); }
  },1500);
};

// Stopping the service from the page, for people who never open a terminal. The desktop
// client has its own "Stop service and quit" in the tray menu, which also closes the window.
if (new URLSearchParams(location.search).get("client")==="desktop") $("service-settings").hidden=true;
$("stop-service").onclick=async()=>{
  if (!confirm(t("settings.stop.confirm"))) return;
  $("stop-service").disabled=true;
  try {
    await api("/api/shutdown",{});
  } catch (failure) {
    $("stop-service").disabled=false;
    $("directories-note").textContent=serverText(failure.message);
    return;
  }
  $("settings-dialog").close();
  // Nothing on the page works without the service, so this notice stays until a reload.
  $("stopped-dialog").addEventListener("cancel",(event)=>event.preventDefault());
  $("stopped-dialog").showModal();
};

$("sampling-reset").onclick=()=>{ if(samplingDefaults) fillSampling(samplingDefaults); };
