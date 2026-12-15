//! Core Ruby semantics of the evaluator, checked through `def caveats`.

mod common;

use common::{TempDir, install_context, mac_arm};
use ferment_rb::{Error, ErrorKind, load_formula};

/// Evaluate `body` as the body of `def caveats` with install-time paths.
fn eval(body: &str) -> Result<String, Error> {
    eval_after("", body)
}

/// Like `eval`, with `top` (modules, helper classes) before the formula class.
fn eval_after(top: &str, body: &str) -> Result<String, Error> {
    let src = format!(
        "{top}class Demo < Formula\n  version \"1.2.3\"\n  CONST = {{ a: 1, \"b\" => [2, 3] }}\n  def helper(x, y = 10, *rest, key: 5)\n    x + y + rest.sum + key\n  end\n  def caveats\n{body}\n  end\nend\n"
    );
    let def = load_formula(&src, "demo", &mac_arm())?;
    let tmp = TempDir::new("ruby");
    let ctx = install_context(&tmp.0, "demo", "1.2.3");
    def.caveats(&ctx).map(|c| c.unwrap_or_default())
}

#[track_caller]
fn check(body: &str, expected: &str) {
    match eval(body) {
        Ok(v) => assert_eq!(v, expected, "for:\n{body}"),
        Err(e) => panic!("for:\n{body}\nerror: {e}"),
    }
}

#[test]
fn literals_and_interpolation() {
    check(r#""a#{1 + 2}b#{nil}c#{:sym}""#, "a3bcsym");
    check(r#"'no #{interp} \' x'"#, "no #{interp} ' x");
    check(r#"%w[a b c].join("-")"#, "a-b-c");
    check(r#"%i[a b].inspect"#, "[:a, :b]");
    check("<<~EOS\n      x\n        y\n    EOS", "x\n  y\n");
    check("<<-EOS.strip\n  keep  \n    EOS", "keep");
    check("<<~'EOS'\n  #{raw}\n  EOS", "#{raw}\n");
    check(r#""tab\tnl\\n""#, "tab\tnl\\n");
    check(
        "0o17.to_s + 0x10.to_s + 0b11.to_s + 1_000.to_s + 0755.to_s",
        "151631000493",
    );
    check("1.5.to_s + 2.0.to_s", "1.52.0");
}

#[test]
fn control_flow() {
    check(
        "x = 0\n[1, 2, 3, 4].each { |i| next if i.even?; x += i }\nx.to_s",
        "4",
    );
    check(
        "r = [1, 2, 3].each do |i|\n  break i * 10 if i == 2\nend\nr.to_s",
        "20",
    );
    check("i = 0\nwhile i < 5\n  i += 1\nend\ni.to_s", "5");
    check(
        "case 3\nwhen 1, 2 then \"low\"\nwhen 3 then \"three\"\nelse \"other\"\nend",
        "three",
    );
    check(
        "case\nwhen false then \"a\"\nwhen 1 > 0 then \"b\"\nend",
        "b",
    );
    check("v = nil\nv ||= \"set\"\nv ||= \"again\"\nv", "set");
    check("@iv ||= [1]\n@iv << 2\n@iv.length.to_s", "2");
    check("return \"early\" if true\n\"late\"", "early");
    check("x = (true and not false) ? \"y\" : \"n\"\nx", "y");
    check("unless 1 == 2 then \"u\" else \"v\" end", "u");
    check("a = [1, 2]\na[5] = 6\na.compact.inspect", "[1, 2, 6]");
    check("nil&.foo.to_s + \"|\"", "|");
}

#[test]
fn methods_blocks_and_collections() {
    check("helper(1).to_s", "16");
    check("helper(1, 2, 3, 4, key: 0).to_s", "10");
    check("CONST[:a].to_s + CONST[\"b\"].last.to_s", "13");
    check("CONST.map { |k, v| k.to_s }.join(\",\")", "a,b");
    check(
        "CONST.each_with_object([]) { |(k, v), acc| acc << k }.inspect",
        "[:a, \"b\"]",
    );
    check(
        "[[1, :a], [2, :b]].map { |n, s| \"#{s}#{n}\" }.join",
        "a1b2",
    );
    check("[3, 1, 2].sort.reverse.map(&:to_s).join", "321");
    check("[\"b\", \"a\"].sort_by { |s| s }.first", "a");
    check("[1, 2, 3].select(&:odd?).sum.to_s", "4");
    check(
        "[1, 2, 3].inject(:+).to_s + [1, 2].reduce(10) { |a, b| a + b }.to_s",
        "613",
    );
    check("[1, [2, [3, nil]]].flatten.compact.uniq.length.to_s", "3");
    check("({ a: 1 }.merge(b: 2)).keys.inspect", "[:a, :b]");
    check(
        "h = {}\nh[\"x\"] = 1\nh.fetch(\"y\", 9).to_s + h.key?(\"x\").to_s",
        "9true",
    );
    check(
        "%w[a b].each_with_index { |s, i| @last = \"#{s}#{i}\" }\n@last",
        "b1",
    );
    check("def twice(x) = x * 2\ntwice(4).to_s", "8");
    check("v = [1, 2].find { |x| x > 1 }\nv.to_s", "2");
    check(
        "[\"a\", \"b\"].include?(\"b\").to_s + [].any?.to_s + [nil].all?.to_s",
        "truefalsefalse",
    );
    check("format(\"%s-%03d\", \"v\", 7)", "v-007");
    check("\"%s/%s\" % [\"a\", \"b\"]", "a/b");
}

#[test]
fn strings_versions_and_paths() {
    check(
        "\"Hello World\".downcase.tr(\"lo\", \"01\").sub(\"w\", \"W\")",
        "he001 W1r0d",
    );
    check(
        "\"a,b,,c\".split(\",\").inspect",
        "[\"a\", \"b\", \"\", \"c\"]",
    );
    check("\"  x y  \".split.inspect", "[\"x\", \"y\"]");
    check(
        "\"file.tar.gz\".end_with?(\".gz\", \".xz\").to_s + \"abc\"[1]",
        "trueb",
    );
    check("\"x\\n\".chomp + \"v1.2\".delete_prefix(\"v\")", "x1.2");
    check(
        "version.to_s + version.major.to_s + version.major_minor.to_s",
        "1.2.311.2",
    );
    check(
        "(version > \"1.2\").to_s + (version < Version.new(\"1.10\")).to_s",
        "truetrue",
    );
    check(
        "(MacOS.version >= :sonoma).to_s + (MacOS.version < :tahoe).to_s",
        "truetrue",
    );
    check("(bin/\"x\").to_s.delete_prefix(prefix.to_s)", "/bin/x");
    check(
        "(pkgshare/\"a\"/\"b.txt\").basename.to_s + (doc/\"r.md\").extname",
        "b.txt.md",
    );
    check(
        "(opt_bin/\"x\").relative_path_from(opt_prefix).to_s",
        "bin/x",
    );
    check(
        "Formula[\"openssl@3\"].opt_lib.to_s.delete_prefix(HOMEBREW_PREFIX.to_s)",
        "/opt/openssl@3/lib",
    );
    check(
        "ENV[\"FERMENT_RB_X\"] = \"1\"\nENV.fetch(\"FERMENT_RB_X\")",
        "1",
    );
    check(
        "File.join(\"a\", \"b/\", \"c\") + File.basename(\"/x/y.rb\", \".rb\")",
        "a/b/cy",
    );
    check(
        "File.join(\"https://example.com/\", \"/a.tgz\")",
        "https://example.com/a.tgz",
    );
}

/// Tap code cannot crash or exhaust ferment with huge values.
#[test]
fn limits_stop_huge_values() {
    for body in [
        "(\"ab\" * 2**62).size",
        "\"x\".ljust(10**12)",
        "\"%09999999999d\" % 1",
        "(-(2**62)..2**62).to_a.size",
    ] {
        assert!(eval(body).is_err(), "{body} should fail, not allocate");
    }
    assert!(eval("\"\\u1\u{e9}\u{e9}\"").is_err());
    // Deep nesting is a syntax error, not a stack overflow. fm parses on
    // its main thread (8 MiB of stack); test threads have 2 MiB.
    let on_main_stack = |source: String| {
        std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn(move || eval(&source))
            .unwrap()
            .join()
            .unwrap()
    };
    assert!(on_main_stack(format!("{}1{}", "(".repeat(100_000), ")".repeat(100_000))).is_err());
    assert!(on_main_stack(format!("{}1{}", "\"#{".repeat(5_000), "}\"".repeat(5_000))).is_err());
    assert_eq!(
        on_main_stack(format!("{}1{}", "(".repeat(25), ")".repeat(25))).unwrap(),
        "1"
    );
    // Endless recursion through a proc, and a cyclic array, are errors too.
    assert!(on_main_stack("f = nil\nf = proc { f.call }\nf.call".to_owned()).is_err());
    let cyclic = on_main_stack("a = []\na << a\n\"#{a}\" + a.flatten.size.to_s".to_owned());
    assert!(cyclic.is_err(), "{cyclic:?}");
    assert_eq!(
        on_main_stack("a = []\na << a\nh = {}\nh[:x] = h\n(a == a && h == h).to_s".to_owned())
            .unwrap(),
        "true"
    );
}

#[test]
fn errors_point_at_the_line() {
    let err = eval("x = 1\n\"a\".frobnicate").unwrap_err();
    assert_eq!(err.kind, ErrorKind::Unsupported);
    assert_eq!(err.line, 9);
    assert!(
        err.message.starts_with(
            "`String.frobnicate` is not supported by ferment's Ruby subset (supported: to_s,"
        ),
        "{err}"
    );
    let err = eval("helper").unwrap_err();
    assert_eq!(err.kind, ErrorKind::Invalid);
    assert!(
        err.message
            .contains("`helper` takes 1+ arguments, but the call passed 0"),
        "{err}"
    );
    let err = eval("raise \"boom\"").unwrap_err();
    assert_eq!((err.kind, err.message.as_str()), (ErrorKind::Abort, "boom"));
    let err = eval("\"a\".gsub(/a(?=b)/, \"\")").unwrap_err();
    assert!(err.message.contains("regular expression"), "{err}");
}

#[test]
fn multiple_assignment() {
    check("a, b = [1, 2]\n\"#{a}#{b}\"", "12");
    check("a, b = 1, 2\n\"#{a}#{b}\"", "12");
    check("out, = [\"x\", \"y\"]\nout", "x");
    check("_, err, status = [1, 2, 3]\n\"#{err}#{status}\"", "23");
    check("a, *rest = [1, 2, 3]\n\"#{a}#{rest.inspect}\"", "1[2, 3]");
    check(
        "*init, last = [1, 2, 3]\n\"#{init.inspect}#{last}\"",
        "[1, 2]3",
    );
    check("a, b = 5\n\"#{a}#{b.inspect}\"", "5nil");
    check("x = \"a\", \"b\"\nx.join(\"-\")", "a-b");
}

#[test]
fn global_variables_hold_values() {
    let src = "class Demo < Formula\n  $v = \"1.2\"\n  url \"https://x/demo-#{$v}.tgz\"\n  version $v\nend\n";
    let def = load_formula(src, "demo", &mac_arm()).unwrap();
    assert_eq!(def.version(), Some("1.2"));
    assert_eq!(def.source_url(), Some("https://x/demo-1.2.tgz"));
}

/// Ruby regular expressions: flags, MatchData, `$~`/`$1`, replacement
/// strings, blocks and hashes, `scan`, `split`, `[]`, `case`.
#[test]
fn regular_expressions() {
    check(
        r##"m = /(\w+)AT(\d)(\d)/.match("XdebugAT56"); "#{m[1]} #{m[2]}.#{m[3]}""##,
        "Xdebug 5.6",
    );
    check(r##""v1.2.3"[/\d+\.\d+/]"##, "1.2");
    check(r##""v1.2.3"[/(\d+)\.(\d+)/, 2]"##, "2");
    check(r##""ABC" =~ /b/i ? "yes" : "no""##, "yes");
    check(r##""a1b22c333".scan(/\d+/).join(",")"##, "1,22,333");
    check(
        r##""k=v; x=y".scan(/(\w)=(\w)/).map { |k, v| k + v }.join"##,
        "kvxy",
    );
    check(r##""a, b,c".split(/,\s*/).join("|")"##, "a|b|c");
    check(r##""1.2.3".gsub(/(\d)/, '<\1>')"##, "<1>.<2>.<3>");
    check(r##""1.2.3".sub(/\./) { "-" }"##, "1-2.3");
    check(
        r##""cat dog".gsub(/cat|dog/, "cat" => "dog", "dog" => "cat")"##,
        "dog cat",
    );
    check(r##""line1\nline2" =~ /^line2$/; $~[0]"##, "line2");
    check(r##""v10.4" =~ /v(\d+)/; $1"##, "10");
    check(
        r##"m = "1.22".match(/(?<major>\d+)\.(?<minor>\d+)/); m[:minor]"##,
        "22",
    );
    check(
        r##"case "arm64_sonoma" when /^arm64_/ then "arm" when /x86/ then "intel" else "?" end"##,
        "arm",
    );
    check(r##"/\h+/.match?("cafe") ? "hex" : "no""##, "hex");
    check(r##""x".match(/y/).nil? ? "none" : "some""##, "none");
}

/// The regex API the step executors use: brew's `regexp_options` bits and
/// Ruby replacement strings.
#[test]
fn ruby_regex_for_steps() {
    let re = ferment_rb::ruby_regex(r"v(\d+)", 1).unwrap();
    assert_eq!(
        ferment_rb::ruby_replace(&re, "V1 v2", r"n\1", false),
        "n1 n2"
    );
    assert_eq!(
        ferment_rb::ruby_replace(&re, "V1 v2", r"n\1", true),
        "n1 v2"
    );
    assert!(ferment_rb::ruby_regex("a(?=b)", 0).is_err());
}

#[test]
fn ranges() {
    check(r#"(1..4).map { |i| i * 2 }.join(",")"#, "2,4,6,8");
    check(r#"(1...4).to_a.size.to_s"#, "3");
    check(r#""abcdef"[1..3]"#, "bcd");
    check(r#""abcdef"[2..]"#, "cdef");
    check(r#""abcdef"[0...-2]"#, "abcd");
    check(r#"[1, 2, 3, 4][1..-2].join"#, "23");
    check(r#"(1..10).include?(10) ? "in" : "out""#, "in");
    check(
        r#"case 7 when 1..5 then "low" when 6.. then "high" end"#,
        "high",
    );
    check(r#"(..3).cover?(-50) ? "yes" : "no""#, "yes");
}

/// Inside a module function, `self` is the module and an unqualified call
/// reaches the module's other functions, also when an object's method calls it.
#[test]
fn module_functions_run_with_the_module_as_self() {
    let top = r##"module M
  def self.a
    b + 1
  end
  def self.b
    1
  end
  def self.me
    self.to_s
  end
  def self.kind
    "module"
  end
  def self.ask
    kind
  end
  def self.boom
    raise "boom"
  end
end
class Base
  def self.x
    y
  end
  def self.y
    "base"
  end
end
class Child < Base
end
class Box
  def kind
    "box"
  end
  def run
    M.me + " " + M.ask
  end
  def after_error
    begin
      M.boom
    rescue
    end
    kind
  end
end
"##;
    for (body, expected) in [
        ("M.a.to_s", "2"),
        ("M.me + \" \" + M.ask", "M module"),
        ("Box.new.run", "M module"),
        ("Child.x", "base"),
        ("Box.new.after_error", "box"),
    ] {
        match eval_after(top, body) {
            Ok(v) => assert_eq!(v, expected, "for:\n{body}"),
            Err(e) => panic!("for:\n{body}\nerror: {e}"),
        }
    }
    // A module function that calls itself stops at the depth limit. fm
    // evaluates on its main thread (8 MiB of stack); test threads have 2 MiB.
    let err = std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(|| {
            eval_after(
                "module R\n  def self.again\n    again\n  end\nend\n",
                "R.again",
            )
        })
        .unwrap()
        .join()
        .unwrap()
        .unwrap_err();
    assert!(
        err.message.contains("recursed more than 200 levels"),
        "{err}"
    );
}

#[test]
fn service_names_follow_brew_7() {
    check(
        "plist_name + \" \" + service_name",
        "sh.brew.demo sh.brew.demo",
    );
}

#[test]
fn index_method_by_name() {
    check(r#""v1.2"&.match(/v(\d)/)&.[](1)"#, "1");
}

#[test]
fn rescue_ensure_and_defined() {
    check(
        r##"begin
  raise "boom"
rescue => e
  "caught #{e.message}"
end"##,
        "caught boom",
    );
    check(
        r##"x = (raise "no") rescue "fallback"
x"##,
        "fallback",
    );
    check(
        r##"log = []
begin
  log << "body"
rescue
  log << "rescue"
else
  log << "else"
ensure
  log << "ensure"
end
log.join(",")"##,
        "body,else,ensure",
    );
    check(
        r##"(defined?(CONST) ? "c" : "-") + (defined?(Nope) ? "n" : "-") + (defined?(helper) ? "m" : "-")"##,
        "c-m",
    );
    check(
        r##"Regexp.new("a.c", Regexp::IGNORECASE).match?("ABC") ? "y" : "n""##,
        "y",
    );
    check(
        r##"Regexp.union("a.b", /c+/).match?("ccc") ? "y" : "n""##,
        "y",
    );
}

#[test]
fn interpolated_word_lists_and_metafiles() {
    let words = eval(r##"%W[--prefix=#{prefix} --with-x=#{"a b"} plain].join("|")"##).unwrap();
    assert!(
        words.starts_with("--prefix=/") && words.ends_with("/Cellar/demo/1.2.3|--with-x=a b|plain"),
        "{words}"
    );
    for (name, copy) in [
        ("README.md", true),
        ("LICENSE", true),
        ("License-MIT.txt", true),
        ("COPYING.LESSER", true),
        ("CHANGELOG.rst", true),
        ("TODO", true),
        ("Makefile", false),
        ("readme.c", false),
        ("NEWS.xyz", false),
    ] {
        assert_eq!(ferment_rb::is_metafile(name), copy, "{name}");
    }
}
