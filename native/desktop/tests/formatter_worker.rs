use std::{
    io::{Read, Write},
    process::{Command, Stdio},
    thread,
};

const MAX: usize = 128 * 1024;

fn actual_worker(mode: &str, input: &[u8]) -> Vec<u8> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nexaterm-native"));
    command
        .args(["--internal-format-worker-v1", mode])
        .env_clear();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root);
        }
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    thread::scope(|s| {
        let writer = s.spawn(move || stdin.write_all(input));
        let reader = s.spawn(move || {
            let mut output = Vec::new();
            stdout
                .by_ref()
                .take((MAX + 2) as u64)
                .read_to_end(&mut output)
                .unwrap();
            output
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                child.wait().unwrap();
                panic!("worker failed to exit within test deadline");
            }
            thread::sleep(std::time::Duration::from_millis(5));
        };
        assert!(status.success());
        writer.join().unwrap().unwrap();
        let output = reader.join().unwrap();
        assert!(output.len() <= MAX + 1);
        output
    })
}

#[test]
fn actual_app_worker_formats_js_ts_without_starting_gpui() {
    for (mode, draft) in [
        ("js", "const a={x:1,y:2};\nfunction f(a){return a+1;}\n"),
        (
            "ts",
            "interface A{foo:string;bar:number}\nconst a:A={foo:\"x\",bar:1};\n",
        ),
    ] {
        let response = actual_worker(mode, draft.as_bytes());
        assert_eq!(response.first(), Some(&1));
        let formatted = std::str::from_utf8(&response[1..]).unwrap();
        assert_ne!(formatted, draft);
        assert!(formatted.ends_with('\n'));
        assert_eq!(actual_worker(mode, formatted.as_bytes()), [0]);
    }
}

#[test]
fn actual_app_worker_refuses_invalid_encoding_and_oversized_input() {
    for draft in [
        b"const x = ;".as_slice(),
        b"\xff",
        b"hello\0world",
        b"hello\r\nworld",
    ] {
        assert_eq!(actual_worker("js", draft), [2]);
    }
    assert_eq!(actual_worker("ts", &vec![b'a'; MAX + 1]), [2]);
}

#[test]
fn actual_app_worker_rejects_non_whitelisted_mode_and_extra_argument() {
    for args in [
        vec!["--internal-format-worker-v1", "path/to/script.js"],
        vec!["--internal-format-worker-v1", "js", "extra"],
    ] {
        let status = Command::new(env!("CARGO_BIN_EXE_nexaterm-native"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success());
    }
}

#[test]
fn actual_app_worker_formats_stylesheets_and_refuses_invalid_sources() {
    for (mode, draft) in [
        ("css", ".a{color:red;color:blue;margin:0;}\n"),
        ("scss", "$c:red;\n.a{color:$c;&:hover{color:blue;}}\n"),
        ("less", "@c:red;\n.a{color:@c;}\n"),
    ] {
        let response = actual_worker(mode, draft.as_bytes());
        assert_eq!(response.first(), Some(&1), "{mode}");
        let result = std::str::from_utf8(&response[1..]).unwrap();
        assert_ne!(result, draft);
        assert!(result.ends_with('\n'));
        assert_eq!(actual_worker(mode, result.as_bytes()), [0]);
        assert_eq!(actual_worker(mode, b".a{color:red"), [2]);
        assert_eq!(actual_worker(mode, &vec![b'x'; MAX + 1]), [2]);
    }
}

#[test]
fn actual_app_worker_never_rewrites_raw_css_values_or_comments_unsafely() {
    let source = ".a{--x: a  b; width:var(--x, 1px);}\n";
    let response = actual_worker("css", source.as_bytes());
    if response.first() == Some(&1) {
        let result = std::str::from_utf8(&response[1..]).unwrap();
        assert!(result.contains("--x: a  b;"));
        assert!(result.contains("var(--x, 1px)"));
    } else {
        assert!(response == [0] || response == [2]);
    }
}

#[test]
fn actual_app_worker_formats_html_preserving_text_and_attributes() {
    let draft =
        "<div  class=\"container\"  id=\"box\"><span>Hello</span> <span>world</span></div>\n";
    let response = actual_worker("html", draft.as_bytes());
    assert_eq!(response.first(), Some(&1));
    let output = std::str::from_utf8(&response[1..]).unwrap();
    assert_ne!(draft, output);
    assert!(output.contains("Hello</span> <span>world"));
    assert!(output.contains("class=\"container\""));
    assert!(output.contains("id=\"box\""));
    assert_eq!(actual_worker("html", b"<div>"), [2]);
    assert_eq!(actual_worker("html", b"<p a=1 A=2>x</p>"), [2]);
    assert_eq!(actual_worker("html", &vec![b'x'; MAX + 1]), [2]);
}

#[test]
fn actual_app_worker_formats_explicit_js_and_jsonc_dialects() {
    for (mode, draft) in [
        ("mjs", "export const a={x:1,y:2};\n"),
        ("cjs", "module.exports={x:1,y:2};\n"),
        ("jsx", "const view=<div id=\"x\">{n+1}</div>;\n"),
        ("tsx", "const view=(x:number)=><div>{x+1}</div>;\n"),
        ("jsonc", "{\n// keep\n\"a\":1,\"a\":2,\n}\n"),
    ] {
        let resp = actual_worker(mode, draft.as_bytes());
        assert_eq!(resp.first(), Some(&1), "{mode} should actually format");
        assert_eq!(actual_worker(mode, &resp[1..]), [0]);
    }
}
