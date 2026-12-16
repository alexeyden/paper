const p = plot({width:800,height:360,x:[-6.5,6.5], y:[-1.5,1.5],equalAspect:false});
p.grid();
p.axes();
p.function(Math.sin,{color:"blue",width:3});
p.function(Math.cos,{color:"orange",width:3});
p.text([-5.8,1.32],"sin(x)",{color:"blue"});
p.text([-4.4,1.32],"cos(x)",{color:"orange"});
