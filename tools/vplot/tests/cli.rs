use std::{
    io::Write,
    process::{Command, Output, Stdio},
};
fn run(input: &str, options: &[&str]) -> Output {
    let mut p = Command::new(env!("CARGO_BIN_EXE_vplot"))
        .args(options)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    p.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    p.wait_with_output().unwrap()
}
fn validate(js: &str, valid: bool) -> serde_json::Value {
    let r = run(js, &["--validate", "--json"]);
    assert_eq!(r.status.success(), valid, "{r:?}");
    let json: serde_json::Value = serde_json::from_slice(&r.stdout).unwrap();
    assert_eq!(json["valid"], valid);
    json
}
#[test]
fn formats() {
    let script = include_str!("../examples/rotation.js");
    assert_eq!(validate(script, true)["warnings"], serde_json::json!([]));
    let png = run("canvas(200,100).fillRect(0,0,10,10)", &["--width", "400"]);
    assert_eq!(&png.stdout[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(&png.stdout[16..24], &[0, 0, 1, 144, 0, 0, 0, 200]);
    let vge = run("canvas(200,100).fillRect(0,0,10,10)", &["--format", "vge"]);
    assert_eq!(&vge.stdout[..14], b"VPL1\xc8\0\0\0\x64\0\0\0\x01\x01");
    let svg = run(r#"canvas().fillText("<&>",42,80)"#, &["--format", "svg"]);
    assert!(String::from_utf8(svg.stdout)
        .unwrap()
        .contains("&lt;&amp;&gt;"));
}
#[test]
fn label_alias_matches_plot_text() {
    let source =
        r#"const p=plot();p.label([1,2],"Ремень",{color:"green"});p.label([0,0],"Телефон");"#;
    let options = ["--format", "svg"];
    let result = run(source, &options);
    assert!(result.status.success(), "{:?}", result.stderr);
    assert_eq!(
        result.stdout,
        run(&source.replace("p.label", "p.text"), &options).stdout
    );
}

#[test]
fn coordinates() {
    let js = r#"const q=rotate([3,1],45);
 if(Math.abs(q[0]-Math.SQRT2)>1e-8||Math.abs(q[1]-2*Math.SQRT2)>1e-8) throw Error("rotation");
 plot({width:300,height:300,x:[-1,1],y:[-1,1]}).line([0,0],[1,1]);"#;
    let svg = run(js, &["--format", "svg"]);
    assert!(String::from_utf8(svg.stdout)
        .unwrap()
        .contains("150,150 252,48"));
}
#[test]
fn diagnostics() {
    for js in [
        "throw Error('bad')",
        "canvas(-1,5).fillRect(0,0,2,2)",
        "canvas().fillRect(NaN,1,2,3)",
        "for(let i=0,c=canvas();i<2049;i++) c.fillRect(1,2,3,4)",
        "require('fs')",
        "fetch('example')",
        "while(true){}",
    ] {
        validate(js, false);
    }
    let js = "const p=plot();p.text([0,0],'A');p.text([0,0],'B');p.line([0,0],[10,10]);";
    assert_eq!(validate(js, true)["warnings"].as_array().unwrap().len(), 2);
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn sandboxed_previews() {
    let source = "canvas(200,40).fillRect(0,0,20,20)";
    for theme in ["light", "dark"] {
        let png = run(source, &["--sandbox", "--theme", theme]);
        assert!(png.status.success(), "{:?}", png.stderr);
        assert_eq!(png.stdout, run(source, &["--theme", theme]).stdout);
    }
    for js in ["require('fs')", "while(true){}"] {
        let result = run(js, &["--sandbox"]);
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
    }
}

#[test]
fn charts_with_different_axis_scales_and_color_styles() {
    let source = r##"
const p = plot({x:[-0.6,23.6],y:[0,380],equalAspect:false});
p.grid();
p.axes();
p.polygon([[0,0],[0,64],[1,64],[1,0]],{fill:"#478bc9",stroke:"#123456"});
p.bars([0,40,31,24],{start:2,fill:"#abc123"});
"##;
    let svg = run(source, &["--format", "svg"]);
    assert!(svg.status.success(), "{:?}", svg.stderr);
    let svg = String::from_utf8(svg.stdout).unwrap();
    for color in ["#478bc9", "#123456", "#abc123"] {
        assert!(svg.contains(color), "{color}");
    }
}

#[test]
fn accepts_common_drawing_api_conventions() {
    let source = r#"
const p=plot({width:540,height:340,x:[0,540],y:[0,340]});
p.line([20,20],[500,320],{color:"gray",dash:[6,5]});
p.label([120,120],"array point",{color:"gray"});
p.text(270,200,"numeric point",{color:"gray"});
return p;
"#;
    let json = validate(source, true);
    assert_eq!(json["warnings"], serde_json::json!([]));
    let dashed = run(source, &["--format", "svg"]);
    assert!(dashed.status.success(), "{:?}", dashed.stderr);
    let svg = String::from_utf8(dashed.stdout).unwrap();
    assert!(svg.matches("stroke=\"#").count() > 20);
    assert!(svg.contains("array point") && svg.contains("numeric point"));
}

#[test]
fn labeled_axes_and_independent_grid_steps() {
    let source = r#"
const p=plot({width:720,height:320,x:[-6,7],y:[0,6],equalAspect:false});
p.grid();p.axes({xLabel:"EV relative to base",yLabel:"Probability per step, %"});
p.function(x=>4.433*Math.exp(-x*x/18),{color:"gray"});
"#;
    assert_eq!(validate(source, true)["warnings"], serde_json::json!([]));
    let svg = run(source, &["--format", "svg"]);
    let svg = String::from_utf8(svg.stdout).unwrap();
    assert!(svg.contains("EV relative to base"));
    assert!(svg.contains("Probability per step, %"));

    let render = |options: &str| {
        let js = format!("const p=plot({{x:[0,8],y:[0,8]}});p.grid({options});p.axes({options});");
        let output = run(&js, &["--format", "svg"]);
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(render(""), render("{}"));
    assert_eq!(render("2"), render("{step:2}"));
    let mixed = render("{xStep:2,yStep:4}");
    assert_eq!(mixed, render("{step:2,yStep:4}"));
    // Five x ticks, three y ticks, one shared origin. Eight grid lines.
    assert_eq!(mixed.matches("<text ").count(), 7);
    assert_eq!(mixed.matches("stroke=\"#").count(), 8 + 2 + 8);
    for js in [
        "plot().grid({xStep:0})",
        "plot().axes({yStep:0.001})",
        "plot().axes(Infinity)",
    ] {
        validate(js, false);
    }
}
