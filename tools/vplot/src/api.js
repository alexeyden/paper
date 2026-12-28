"use strict";
(() => {
  const commands = [];
  let width = 640, height = 400;
  const tau = Math.PI * 2;
  const rad = degrees => degrees * Math.PI / 180;
  const polar = ([x,y], r, a) => [x + r*Math.cos(a), y + r*Math.sin(a)];
  const range = (n, fn) => Array.from({length:n}, (_,i) => fn(i));
  let seed = 1;
  Math.random = () => (seed = Math.imul(1664525, seed) + 1013904223 >>> 0) / 4294967296;

  function emit(command) {
    if (commands.length >= 2048) throw Error("command limit exceeded");
    commands.push(command);
  }
  function path(points, color, stroke, alpha=1) {
    color = colorName(color);
    if (!points.every(p => p.length===2 && p.every(Number.isFinite)))
      throw Error("expected finite [x,y] points");
    emit({kind:"Path", points:points.map(([x,y])=>[x,y]), color, stroke, alpha});
  }
  const colors = {gray:"muted",grey:"muted"};
  function colorName(value) { return colors[value] || value; }
  function label(at, value, options={}) {
    if (!Array.isArray(at)) at = [at, value], value = arguments[2], options = arguments[3] || {};
    const [x,y] = at;
    let {color="ink",size=15,align="center"} = options;
    color = colorName(color);
    const lines=String(value).split("\n");
    lines.forEach((text,i)=>{
      const w = Array.from(text).length*size*0.6;
      const left = align==="left" ? x : align==="right" ? x-w : x-w/2;
      emit({kind:"Text",at:[left,y+size*(i-lines.length/2)],text,size,color});
    });
  }
  function canvas(w=640,h=400) {
    if (commands.length) throw Error("set canvas before drawing");
    width=w; height=h;
    let points=[];
    return {
      canvas:{width,height},fillStyle:"ink",strokeStyle:"ink",lineWidth:2,
      globalAlpha:1,font:"16px monospace",textAlign:"left",
      beginPath(){points=[]},
      moveTo(x,y){points=[[x,y]]},
      lineTo(x,y){points.push([x,y])},
      closePath(){if(points.length) points.push(points[0])},
      arc(x,y,r,start,end){
        points.push(...range(65,i=>polar([x,y],r,start+(end-start)*i/64)));
      },
      fill(){path(points,this.fillStyle,0,this.globalAlpha)},
      stroke(){path(points,this.strokeStyle,this.lineWidth,this.globalAlpha)},
      fillRect(x,y,w,h){path([[x,y],[x+w,y],[x+w,y+h],[x,y+h]],this.fillStyle,0,this.globalAlpha)},
      strokeRect(x,y,w,h){path([[x,y],[x+w,y],[x+w,y+h],[x,y+h],[x,y]],this.strokeStyle,this.lineWidth,this.globalAlpha)},
      fillText(text,x,y){
        const size=parseFloat(this.font);
        label([x,y-size*.32],text,{size,color:this.fillStyle,align:this.textAlign});
      }
    };
  }
  function rotate(points,degrees,[cx,cy]=[0,0]){
    const a=rad(degrees),c=Math.cos(a),s=Math.sin(a);
    const turn=([x,y])=>[cx+(x-cx)*c-(y-cy)*s,cy+(x-cx)*s+(y-cy)*c];
    return Array.isArray(points[0]) ? points.map(turn) : turn(points);
  }
  function plot({width:w=640,height:h=420,x:[xmin,xmax]=[-5,5],y:[ymin,ymax]=[-3,3],equalAspect=true}={}){
    canvas(w,h);
    if(!(w>100 && h>100 && xmax>xmin && ymax>ymin)) throw Error("invalid plot dimensions or range");
    let sx=(w-96)/(xmax-xmin),sy=(h-80)/(ymax-ymin);
    if(equalAspect) sx=sy=Math.min(sx,sy);
    const map=([x,y])=>[w/2+(x-(xmin+xmax)/2)*sx,h/2-(y-(ymin+ymax)/2)*sy];
    const stroke=(pts,options={})=>{
      const {color="ink",width=2,opacity=1,dash}=options;
      const paint=options.stroke || color;
      if (dash && dash.length) {
        const [a,b=a]=dash, pattern=a+b;
        if (!(a>0 && b>=0 && pattern>0)) throw Error("dash lengths must be positive");
        const out=[];
        for(let i=1;i<pts.length;i++){
          const [x,y]=pts[i-1],[u,v]=pts[i],length=Math.hypot(u-x,v-y);
          const at=t=>[x+(u-x)*t/length,y+(v-y)*t/length];
          for(let d=0;d<length;d+=pattern)
            out.push([at(d),at(Math.min(d+a,length))]);
        }
        for(const [from,to] of out) path([from,to],paint,width,opacity);
      } else path(pts,paint,width,opacity);
    };
    const autoStep=(lo,hi)=>{
      const target=(hi-lo)/8;
      const unit=10**Math.floor(Math.log10(target));
      const ratio=target/unit;
      return unit*(ratio<=1 ? 1 : ratio<=2 ? 2 : ratio<=5 ? 5 : 10);
    };
    const xStep=autoStep(xmin,xmax),yStep=autoStep(ymin,ymax);
    const tickOptions=value=>{
      if(value==null) value={};
      if(typeof value==="number") value={step:value};
      if(typeof value!=="object" || Array.isArray(value))
        throw Error("expected a tick step or options object");
      const {step,xStep:dx=step ?? xStep,yStep:dy=step ?? yStep,xLabel,yLabel}=value;
      return {dx,dy,xLabel,yLabel};
    };
    const ticks=(lo,hi,step,fn)=>{
      if(!(Number.isFinite(step) && step>0 && (hi-lo)/step<=128)) throw Error("invalid tick spacing");
      const first=Math.ceil(lo/step),last=Math.floor(hi/step);
      if(!Number.isFinite(first) || !Number.isFinite(last)) throw Error("invalid tick spacing");
      const count=Math.min(129,last-first+1);
      for(let i=0;i<count;i++) fn(Number(((first+i)*step).toPrecision(10)));
    };
    const clamp=(n,lo,hi)=>Math.max(lo,Math.min(n,hi));
    const x0=clamp(0,xmin,xmax),y0=clamp(0,ymin,ymax);
    const p={
      line(a,b,o){stroke([map(a),map(b)],o)},
      polyline(pts,o){stroke(pts.map(map),o)},
      text(at,value,o){
        if(Array.isArray(at)) label(map(at),value,o);
        else label(map([at,value]),arguments[2],arguments[3]);
      },
      grid(options){
        const {dx,dy}=tickOptions(options);
        const o={color:"muted",width:1,opacity:.22};
        ticks(xmin,xmax,dx,x=>p.line([x,ymin],[x,ymax],o));
        ticks(ymin,ymax,dy,y=>p.line([xmin,y],[xmax,y],o));
      },
      axes(options){
        const {dx,dy,xLabel,yLabel}=tickOptions(options);
        const o={color:"muted",width:1.5,size:12};
        p.line([xmin,y0],[xmax,y0],o);p.line([x0,ymin],[x0,ymax],o);
        ticks(xmin,xmax,dx,x=>{
          const [a,b]=map([x,y0]);stroke([[a,b-3],[a,b+3]],o);
          label([a+(x===x0 ? -10 : 0),b+15],x,o);
        });
        ticks(ymin,ymax,dy,y=>{
          const [a,b]=map([x0,y]);stroke([[a-3,b],[a+3,b]],o);
          if(y!==y0)label([a-8,b],y,{...o,align:"right"});
        });
        // Keep titles in the canvas margins even when zero lies inside the plot.
        if(xLabel!=null) label([w/2,h-10],xLabel,{size:13});
        if(yLabel!=null) label([map([xmin,ymax])[0],15],yLabel,{size:13,align:"left"});
      },
      point(at,{color="ink",radius=4,label:name,offset=[0,-16]}={}){
        const [x,y]=map(at);
        path(range(24,i=>polar([x,y],radius,i*tau/24)),color,0);
        if(name!=null)label([x+offset[0],y+offset[1]],name,{color});
      },
      polygon(pts,o={}){
        const pixels=pts.map(map);
        if (typeof o.fill==="string") path(pixels,o.fill,0,o.opacity ?? 1);
        else if (o.fill) path(pixels,o.color||"ink",0,o.fill);
        stroke([...pixels,pixels[0]],o);
        if(o.labels){
          const avg=k=>pixels.reduce((n,q)=>n+q[k],0)/pixels.length;
          const cx=avg(0),cy=avg(1);
          pixels.forEach(([x,y],i)=>{
            const a=Math.atan2(y-cy,x-cx);
            p.point(pts[i],{color:o.color,label:o.labels[i],offset:polar([0,0],18,a)});
          });
        }
      },
      bars(values,{start=0,step=1,baseline=0,barWidth=step*.75,...style}={}){
        if(!Array.isArray(values) || !values.every(Number.isFinite) || !(step>0 && barWidth>0))
          throw Error("bars expects finite values and positive step and barWidth");
        values.forEach((value,i)=>{
          if(value===baseline) return;
          const left=start+i*step-barWidth/2,right=left+barWidth;
          p.polygon([[left,baseline],[left,value],[right,value],[right,baseline]],{fill:1,...style});
        });
      },
      circle([x,y],r,o){p.polygon(range(64,i=>polar([x,y],r,i*tau/64)),o)},
      arrow(a,b,o={}){
        const start=map(a),end=map(b);
        const angle=Math.atan2(start[1]-end[1],start[0]-end[0]);
        stroke([start,end],o);
        path([end,polar(end,10,angle-.42),polar(end,10,angle+.42)],o.stroke||o.color||"ink",0);
      },
      angle(center,a,b,{radius=32,color="orange",label:name}={}){
        const c=map(center);
        const heading=q=>Math.atan2(map(q)[1]-c[1],map(q)[0]-c[0]);
        const start=heading(a),d=heading(b)-start;
        const span=Math.atan2(Math.sin(d),Math.cos(d));
        stroke(range(33,i=>polar(c,radius,start+span*i/32)),{color});
        if(name!=null)label(polar(c,radius+20,start+span/2),name,{color});
      },
      function(fn,o={}){
        let pts=[];
        const flush=()=>{if(pts.length>1)p.polyline(pts,o);pts=[]};
        for(let i=0;i<=512;i++){
          const x=xmin+(xmax-xmin)*i/512,y=fn(x);
          if(Number.isFinite(y)&&y>=ymin&&y<=ymax)pts.push([x,y]);else flush();
        }
        flush();
      }
    };
    p.label=p.text;
    return p;
  }
  Object.assign(globalThis,{canvas,rotate,plot,__scene:()=>JSON.stringify({width,height,commands})});
})();
