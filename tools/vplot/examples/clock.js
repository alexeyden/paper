const ctx = canvas(720,200);
ctx.fillStyle = "ink";
ctx.fillText("CLK",16,62);
ctx.fillText("DATA",16,144);
function signal(values, y, color) {
  ctx.strokeStyle = color;
  ctx.lineWidth = 2;
  ctx.beginPath();
  values.forEach((v,i) => {
    const x = 80 + i * 608 / values.length;
    const level = y - v*44;
    if (i===0) ctx.moveTo(x, level);
    else ctx.lineTo(x, level);
    ctx.lineTo(80 + (i+1)*608/values.length, level);
  });
  ctx.stroke();
}
signal(Array.from({length:16},(_,i)=>i%2),80,"muted");
signal([1,0,1,1,0,0,1,0],162,"blue");
