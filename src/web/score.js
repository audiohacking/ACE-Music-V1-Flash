// ABCJS supplies the shared note and source offsets for all three score views.
const pitchNames = ["=C", "^C", "=D", "^D", "=E", "=F", "^F", "=G", "^G", "=A", "^A", "=B"];
const noteToken = /^([_^=]*)([A-Ga-g])([,']*)(\d*\/?\d*)\s*$/;

function abcPitch(midi) {
  const octave = Math.floor(midi / 12) - 5;
  const [accidental, note] = pitchNames[((midi % 12) + 12) % 12];
  if (octave < 1) return accidental + note + ",".repeat(-octave);
  return accidental + note.toLowerCase() + "'".repeat(octave - 1);
}

function units(value) {
  const numerator = Math.round(value * 64);
  const denominator = 64;
  if (numerator % denominator === 0) return numerator === denominator ? "" : String(numerator / denominator);
  const gcd = (a,b) => b ? gcd(b,a % b) : a;
  const divisor = gcd(numerator, denominator);
  return (numerator / divisor === 1 ? "" : numerator / divisor) + "/" + denominator / divisor;
}

export function inspectABC(source, closed) {
  if (!globalThis.ABCJS) throw new Error("The staff notation component is not installed");
  if (!/^K:/m.test(source)) return null;
  const tune = ABCJS.parseOnly(source)[0];
  if (!tune) return null;
  const sound = tune.setUpAudio({});
  const scale = 240 / (sound.tempo || 120);
  const voices = new Map();
  for (const line of tune.lines) (line.staff || []).forEach((staff, s) => {
    (staff.voices || []).forEach((elements, v) => {
      const key = `${s}:${v}`;
      const voice = voices.get(key) || {time:0,bars:[],notes:[]};
      for (const element of elements) {
        if (element.el_type === "note") {
          voice.notes.push({at: voice.time, char: element.startChar, end:element.endChar});
          voice.time += element.duration || 0;
        }
        if (element.el_type === "bar" && voice.time > (voice.bars.at(-1)?.time || 0) && element.endChar > 0) {
          voice.bars.push({time:voice.time,char:element.endChar});
        }
      }
      voices.set(key, voice);
    });
  });
  const tracks = Array.from(voices.values()).filter((voice) => voice.notes.length);
  const declared = [...source.matchAll(/^V:\s*([^\s\]]+)/gm)].map((match) => match[1]);
  const expected = new Set(declared).size;
  const bars = tracks.length && tracks.length >= expected ? Math.min(...tracks.map((voice) => voice.bars.length)) : 0;
  const whole = closed ? sound.totalDuration : bars ? Math.min(...tracks.map((voice) => voice.bars[bars-1].time)) : 0;
  const parsedNotes = sound.tracks.flatMap((track,index) => track.filter((event) => event.cmd === "note")
    .map((event) => ({...event, track:index, time:event.start * scale, length:event.duration * scale})));
  // In a growing score, only release notes that end inside the common, complete bars.
  const notes = parsedNotes.filter((note) => closed || note.start + note.duration <= whole + 1e-7);
  const limit = Math.max(0, ...notes.map((note) => note.time + note.length), (whole || 0) * scale);
  const unit = source.match(/^L:\s*(\d+)\/(\d+)/m);
  return {source,tracks,bars,notes,limit,scale,unit:unit ? Number(unit[1]) / Number(unit[2]) : 1/8};
}

export class Score {
  constructor(canvas, onPosition, onChange, onError) {
    this.canvas = canvas; this.onPosition = onPosition; this.onChange = onChange; this.onError = onError;
    this.source = ""; this.position = 0; this.wanted = false; this.finished = false;
    this.nodes = new Set(); this.selected = null; this.renderBars = 0; this.batch = 4;
    // Every roll edit rewrites the source; the stack is what makes that safe.
    this.history = [];
    new ResizeObserver(() => this.draw()).observe(canvas);
    this.bindEditor();
  }
  undo() {
    const previous = this.history.pop();
    if (previous !== undefined) this.update(previous, true, true);
  }
  update(source, closed=false, edit=false) {
    this.updateModel(inspectABC(source, closed), closed, edit);
  }
  updateModel(model, closed=false, edit=false) {
    if (this.edited && !edit) return;
    if (!model) return;
    if (!closed && (model.bars === 0 || (this.renderBars > 0 && model.bars - this.renderBars < this.batch))) return;
    if (!edit && this.cap && model.limit > this.cap) {
      const endpoints = model.tracks.map((voice) => voice.bars.filter((bar) => bar.time * model.scale <= this.cap).at(-1));
      model.limit = endpoints.length && endpoints.every(Boolean) ? Math.min(...endpoints.map((bar) => bar.time * model.scale)) : 0;
      model.notes = model.notes.filter((note) => note.time + note.length <= model.limit + 1e-7);
    }
    this.model = model; this.source = model.source; this.finished = closed; this.renderBars = model.bars;
    this.position = Math.min(this.position, model.limit);
    this.edited ||= edit;
    this.selected = null;
    this.onChange(model, edit);
    this.draw();
  }
  reset() {
    this.wanted = false; this.finished = false; this.position = 0; this.stopNodes();
    this.model = null; this.source = ""; this.edited = false; this.selected = null; this.renderBars = 0;
    this.history = [];
    this.onPosition("paused", 0, 0);
    this.draw();
  }
  async toggle() {
    if (!this.model?.limit) return;
    this.context ||= new AudioContext();
    await this.context.resume();
    if (!this.wanted && this.position >= this.model.limit && this.finished) this.position = 0;
    this.wanted = !this.wanted;
    this.stopNodes();
    if (this.wanted) {
      this.lastTick = this.context.currentTime;
      this.scheduleUntil = this.position;
      if (!this.timer) this.timer = setInterval(() => this.tick(), 25);
    } else this.onPosition("paused", this.position, this.model.limit);
  }
  seek(seconds) {
    this.position = Math.max(0,Math.min(seconds,this.model?.limit || 0));
    this.scheduleUntil = this.position;
    this.lastTick = this.context?.currentTime || 0;
    this.stopNodes();
    this.onPosition(this.wanted ? "playing" : "paused",this.position,this.model?.limit || 0);
    this.draw();
  }
  stopNodes() {
    for (const node of this.nodes) { try { node.stop(); } catch {} }
    this.nodes.clear();
    this.scheduleUntil = this.position;
  }
  tick() {
    if (!this.wanted || !this.model) return;
    const now = this.context.currentTime;
    const prior = this.position;
    const limit = this.model.limit;
    this.position = Math.min(limit, this.position + (this.waiting ? 0 : now - this.lastTick));
    this.lastTick = now;
    const until = Math.min(limit, this.position + 0.15);
    const offset = this.waiting ? now : now - (this.position - prior);
    for (const note of this.model.notes) if (note.time >= this.scheduleUntil - 1e-7 && note.time < until) {
      const when = Math.max(now, offset + note.time - prior);
      this.sound(note.pitch, note.length, when);
    }
    this.scheduleUntil = Math.max(this.scheduleUntil,until);
    this.waiting = this.position >= limit;
    const state = this.waiting ? (this.finished ? "ended" : "buffering") : "playing";
    if (state === "ended") this.wanted = false;
    this.onPosition(state,this.position,limit);
    this.draw();
  }
  sound(pitch,duration,when) {
    const osc = this.context.createOscillator();
    const volume = this.context.createGain();
    const end = when + Math.max(.035,duration);
    osc.type = "triangle"; osc.frequency.value = 440 * 2 ** ((pitch - 69) / 12);
    volume.gain.setValueAtTime(.0001,when);
    volume.gain.linearRampToValueAtTime(.065,when + .012);
    volume.gain.exponentialRampToValueAtTime(.0001,end);
    osc.connect(volume).connect(this.context.destination);
    osc.start(when); osc.stop(end);
    this.nodes.add(osc);
    osc.onended = () => { this.nodes.delete(osc); osc.disconnect(); volume.disconnect(); };
  }
  draw() {
    const el=this.canvas, width=Math.round(el.clientWidth*devicePixelRatio), height=Math.round(el.clientHeight*devicePixelRatio);
    if (!width || !height) return;
    if (el.width !== width || el.height !== height) { el.width=width; el.height=height; }
    const c=el.getContext("2d"); c.clearRect(0,0,width,height);
    const pitches=(this.model?.notes || []).map((note)=>note.pitch);
    this.low=Math.min(48,...pitches); this.high=Math.max(75,...pitches);
    this.rows=this.high-this.low+1; this.duration=Math.max(8,this.model?.limit || 0);
    const stride=height/this.rows;
    const colors=new Set([1,3,6,8,10]);
    for (let i=0;i<this.rows;i++) {
      c.fillStyle=colors.has((this.high-i)%12)?"#0a0a0a":"#111111";
      c.fillRect(0,i*stride,width,Math.ceil(stride));
    }
    const beat=(this.model?.scale || 2)/4;
    c.strokeStyle="#262626"; c.lineWidth=1; c.beginPath();
    for(let t=0;t<=this.duration;t+=4*beat) { const x=t/this.duration*width;c.moveTo(x,0);c.lineTo(x,height); }
    c.stroke();
    for (const note of this.model?.notes || []) {
      const x=note.time/this.duration*width;
      const y=(this.high-note.pitch)*stride;
      c.fillStyle=note===this.selected?"#ffffff":note.track%2?"#8fa6ff":"#2f5bff";
      c.fillRect(x,y+1,Math.max(2,note.length/this.duration*width-1),Math.max(2,stride-2));
    }
    const x=this.position/this.duration*width;
    c.strokeStyle="#f6f6f6";c.beginPath();c.moveTo(x,0);c.lineTo(x,height);c.stroke();
  }
  coordinates(event) {
    const box=this.canvas.getBoundingClientRect();
    return {
      time:(event.clientX-box.left)/box.width*this.duration,
      pitch:this.high-Math.floor((event.clientY-box.top)/box.height*this.rows),
    };
  }
  bindEditor() {
    this.canvas.tabIndex=0;
    this.canvas.addEventListener("pointerdown", (e) => {
      const {time,pitch}=this.coordinates(e);
      this.selected=this.model?.notes.find((note)=>note.pitch===pitch && note.time<=time && note.time+note.length>=time);
      this.drag=this.selected ? {time,pitch,resize:time>this.selected.time+.75*this.selected.length} : null;
      if (!this.selected) this.seek(time);
      else this.canvas.setPointerCapture(e.pointerId);
      this.draw();
    });
    this.canvas.addEventListener("pointerup",(e)=>{
      if(!this.drag || !this.selected) return;
      const next=this.coordinates(e), note=this.selected, old=this.drag;
      this.drag=null;
      if (next.pitch!==old.pitch) this.edit(note, "pitch", next.pitch);
      else if (Math.abs(next.time-old.time)>.05) this.edit(note,old.resize?"duration":"move",next.time-old.time);
    });
    this.canvas.addEventListener("dblclick",(e)=>{
      if (!this.model) return;
      const {time,pitch}=this.coordinates(e);
      const nearby=this.model.notes.find((note)=>note.time>=time);
      if(nearby && nearby.startChar>=0) this.apply(nearby.startChar,nearby.startChar,abcPitch(pitch)+" ");
    });
    this.canvas.addEventListener("keydown",(e)=>{
      if(e.key==="Delete" && this.selected) { e.preventDefault(); this.edit(this.selected,"delete",0); }
      if((e.metaKey||e.ctrlKey) && e.key.toLowerCase()==="z") { e.preventDefault(); this.undo(); }
    });
  }
  apply(start,end,value) {
    this.history.push(this.source);
    if (this.history.length > 60) this.history.shift();
    this.update(this.source.slice(0,start)+value+this.source.slice(end),true,true);
  }
  edit(note, mode, value) {
    const raw=this.source.slice(note.startChar,note.endChar), match=raw.match(noteToken);
    if(!match || note.startChar<0) {
      this.onError("Change this chord, tuplet or ornament in the ABC source");
      return;
    }
    if(mode==="pitch") this.apply(note.startChar,note.endChar,abcPitch(value)+match[4]+" ");
    if(mode==="delete") this.apply(note.startChar,note.endChar,"z"+match[4]+" ");
    if(mode==="duration") {
      const steps=Math.max(.25,Math.round((note.length+value)/this.model.scale/this.model.unit*4)/4);
      this.apply(note.startChar,note.endChar,match[1]+match[2]+match[3]+units(steps)+" ");
    }
    if(mode==="move") {
      const target=this.model.notes.find((candidate)=>candidate.track===note.track && candidate.time>=note.time+value);
      if(!target || target===note || target.startChar<0) return;
      this.history.push(this.source);
      if(this.history.length>60) this.history.shift();
      const removed=this.source.slice(0,note.startChar)+this.source.slice(note.endChar);
      const index=target.startChar-(target.startChar>note.startChar ? raw.length : 0);
      this.update(removed.slice(0,index)+raw+removed.slice(index),true,true);
    }
  }
  retakePrefix() {
    if (!this.model || this.edited) throw new Error("Redoing from a bar needs the score as it was generated");
    const {tracks,bars,scale}=this.model;
    let offset=0;
    for (let i=0;i<bars;i++) {
      const positions=tracks.map((voice)=>voice.bars[i]);
      if (positions.some((bar)=>bar.time*scale>this.position)) break;
      const end=Math.max(...positions.map((bar)=>bar.char));
      // Retake only where the actual serialized prefix ends on a boundary in every voice.
      if (tracks.every((voice)=>!voice.notes.some((note)=>note.at>=voice.bars[i].time && note.char>=0 && note.char<end))) offset=end;
    }
    if (!offset) {
      const header=this.source.match(/^K:[^\n]*\n/m);
      if (header) offset=header.index+header[0].length;
    }
    if (!offset) throw new Error("There is no complete bar to continue from at this position");
    return this.source.slice(0,offset);
  }
}
