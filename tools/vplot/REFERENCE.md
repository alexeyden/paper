# vplot JavaScript reference

Write a synchronous script. Choose one coordinate system per script. Points
are [x,y] pairs. Colors are ink, paper, muted, accent, blue, green, red,
orange, purple, black, white, gray/grey or #RRGGBB. The theme resolves named colors.

## Cartesian plots

```js
const p = plot({width:640, height:520, x:[-2,5], y:[-1,5]});
p.grid();
p.axes();
const t = [[3,1],[4,2],[1,2]];
const r = rotate(t,45);
p.polygon(t,{color:"blue",fill:0.2,labels:["A","B","C"]});
p.polygon(r,{color:"green",fill:0.2,labels:["A′","B′","C′"]});
p.angle([0,0],t[0],r[0],{label:"45°"});
```

- plot({width:640,height:420,x:[-5,5],y:[-3,3],equalAspect:true})
  returns a plot. Positive y goes up. Set equalAspect to false to stretch
  independently. Leave room inside the domain for labels.
- rotate(pointOrPoints,degrees,center=[0,0]) returns new coordinates.
  Positive angles turn counterclockwise.
- p.grid(), p.axes() choose tick spacing independently for each axis.
  Pass a positive numeric step to use the same spacing on both axes,
  with at most 128 intervals per axis. Both methods also accept an
  options object with step, xStep and yStep. Per-axis steps override step.
  Omitted steps use automatic spacing. Pass the same options to both
  methods to align grid lines and ticks.
- p.axes({xLabel:"Time (s)",yLabel:"Speed (m/s)",xStep:2,yStep:5})
  places the x title below the plot and the y title above it, horizontally.
  Either title can be omitted.
- p.line(a,b,style), p.arrow(a,b,style), p.polyline(points,style). A line
  style can include dash:[on,off].
  Optional style defaults to {color:"ink",width:2,opacity:1}.
- p.polygon(points,style), p.circle(center,radius,style). Set fill to a color
  string or use a numeric opacity from 0 to 1 with color. Set stroke to a
  color string to override the outline color. Polygon labels are an array
  of vertex names.
- p.bars(values,{start:0,step:1,baseline:0,barWidth:0.75,fill:"blue"})
  draws values at successive x positions. The default bar width is 75% of
  step. Use equalAspect:false for charts with different x and y units.
- p.point(at,{color,radius:4,label,offset:[0,-16]}) places a marker.
- p.text(at,value,{color,size:15,align:"center"}) also accepts "left"
  or "right" and newline escapes. p.label(at,value,style) is an alias for p.text. Text also accepts
  p.text(x,y,value). A trailing return p; is accepted.
- p.angle(center,a,b,{color,radius:32,label}) draws the shorter arc.
- p.function(x=>Math.sin(x),style) samples 513 values across the x domain.
  Nonfinite and out-of-range samples break the line.
- Circle radii are plot units. Marker and angle radii, stroke widths, font
  sizes and label offsets are pixels. Positive pixel offsets go down.

## Pixel drawing

```js
const ctx = canvas(400,200);
ctx.fillStyle = "blue";
ctx.fillRect(20,30,160,50);
ctx.fillStyle = "ink";
ctx.fillText("Result",20,110);
```

canvas(width,height) starts at the top left with positive y down. Supported
Canvas subset: fillRect, strokeRect, fillText, beginPath, moveTo, lineTo,
arc(cx,cy,r,start,end) in radians, closePath, fill, stroke. One subpath
per drawing operation. moveTo starts a fresh subpath. Properties: fillStyle,
strokeStyle, lineWidth, globalAlpha for geometry, textAlign, font (size in
pixels followed by monospace). Use beginPath before a new shape.

Use positive integer dimensions up to 4096. Up to 2048 commands, 1024
vertices per path and 32768 total points. No browser, imports or Node APIs.
