use unicode_width::UnicodeWidthStr;
use unicode_segmentation::UnicodeSegmentation;
use std::sync::LazyLock;
use regex::Regex;

pub fn clip(text:&str,width:usize)->&str {
 let mut left=width;
 for (i,c) in text.grapheme_indices(true){
 let Some(n)=left.checked_sub(c.width()) else{return &text[..i]}; left=n;
 } text
}
pub fn styled(text:&str,style:&str,color:bool)->String{
 if color && !style.is_empty() && !text.is_empty(){format!("\x1b[{style}m{text}\x1b[0m")}else{text.to_owned()}
}
#[derive(Default,Clone,Copy,PartialEq)]
pub enum Density {#[default] Rich,Compact,Plain}
impl Density{
 pub fn effective(self,w:usize)->Self{if w<24{Self::Plain}else if w<40 && self==Self::Rich{Self::Compact}else{self}}
}
const PALETTE:[[u8;5];13]=[[70,83,107,60,90],[149,163,188,146,90],[243,246,255,255,97],[101,242,208,86,96],[130,168,255,111,94],[167,139,250,141,95],[244,114,182,212,95],[112,227,168,79,92],[255,208,128,222,93],[255,133,147,210,91],[181,154,255,141,95],[98,221,251,81,96],[210,219,235,189,37]];
pub fn paint(s:&str,i:usize,color:bool)->String{tint(s,PALETTE[i],color)}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ColorTier { Plain, Ansi, Indexed, TrueColor }

impl ColorTier {
    pub fn detect(color: bool) -> Self {
        if !color { return Self::Plain; }
        let ct = std::env::var("COLORTERM").unwrap_or_default();
        let term = std::env::var("TERM").unwrap_or_default();
        Self::from_env(&ct, &term)
    }

    fn from_env(ct: &str, term: &str) -> Self {
        if matches!(ct, "truecolor" | "24bit") || term.contains("direct") {
            Self::TrueColor
        } else if term.contains("256") {
            Self::Indexed
        } else {
            Self::Ansi
        }
    }

    fn tint(self, s: &str, [r,g,b,n,a]: [u8;5], attrs: &str) -> String {
        let code = match self {
            Self::Plain => return s.to_owned(),
            Self::TrueColor => format!("{attrs}38;2;{r};{g};{b}"),
            Self::Indexed => format!("{attrs}38;5;{n}"),
            Self::Ansi => format!("{attrs}{a}"),
        };
        styled(s, &code, true)
    }

    pub fn thinking(self, prefix: &str, text: &str) -> String {
        let attrs = if self == Self::Ansi { "2;3;" } else { "3;" };
        self.tint(prefix, [100,116,139,67,36], "")
            + &self.tint(text, [148,163,184,103,36], attrs)
    }

    pub fn thought(self, label: &str) -> String {
        self.tint(label, [96,165,250,68,36], "")
    }

    pub fn error_badge(self, badge: &str) -> String {
        self.tint(badge, [220,38,38,203,31], "1;")
    }

    pub fn error_text(self, text: &str) -> String {
        self.tint(text, [239,68,68,203,31], "")
    }

    pub fn error_gutter(self, gutter: &str) -> String {
        self.tint(gutter, [190,72,89,167,31], "")
    }

    pub fn error(self, text: &str) -> String {
        let text = crate::clean(text).replace('\t', "    ");
        let mut lines = text.trim_end().lines();
        let first = lines.next().unwrap_or_default();
        let mut result = self.error_badge(if first.is_empty() { "✗" } else { "✗ " });
        result += &self.error_text(first);
        for line in lines {
            result.push('\n');
            result += &self.error_gutter("  │ ");
            result += &self.error_text(line);
        }
        result
    }
}
fn tint(s:&str,palette:[u8;5],color:bool)->String{
 ColorTier::detect(color).tint(s,palette,"")
}
fn middle(s:&str,n:usize)->String{
 if s.width()<=n{return s.into()}
 let a=clip(s,n/3);
 let mut left=n-1-a.width();
 let mut start=s.len();
 for (i,g) in s.grapheme_indices(true).rev(){if g.width()>left{break} left-=g.width();start=i}
 format!("{a}…{}",&s[start..])
}
pub fn banner(width:usize,sigil:bool,compact:bool,color:bool,path:&str,model:&str,mode:&str)->String{
 // No terminal is this wide, and an unbounded one would overflow the frame's capacity.
 let width=width.min(1024);
 let clean=|s:&str|crate::clean(s).replace(['\t','\n']," ");
 let (path,model,mode)=(clean(path),clean(model),clean(mode));
 if width<24{return format!("{}\n",clip("LYON",width))}
 if width<40{return format!("LYON  {}\n",middle(&path,width-6))}
 let mini=width<76||compact;
 // The frame follows the terminal: two columns short of its edge, so the wide banner
 // fills a 160-column window as it does an 80-column one.
 let n=if mini{40}else{width.saturating_sub(2)};
 let title=if mini{if sigil{"◥ ◤  L Y O N".into()}else{"╱╱ LYON".into()}}else{format!("Lyon {} / {}",env!("CARGO_PKG_VERSION"),if sigil{"SIGIL"}else{"EDGE"})};
 let rail=|s:&str|paint(s,0,color);
 let mut out=format!("{}{}{}\n",rail("╭─ "),paint(&title,3,color),rail(&format!(" {}╮","─".repeat(n-5-title.width()))));
 let mut row=|art:&str,body:&str,ready:bool|{
 let room=n-2-art.width()-if ready{8}else{0};
 let body=clip(body,room);
 out+=&rail("│");
 for (x,c) in art.chars().enumerate(){
 if c==' '{out.push(c);continue}
 let mut p=PALETTE[if sigil{if matches!(c,'◥'|'◤'){3}else{4}}else{3+(x*3+20)/41}];
 if !sigil{
 let i=(x*3/41).min(2);
 let t=x*3-i*41;
 for j in 0..3{p[j]=((PALETTE[3+i][j] as usize*(41-t)+PALETTE[4+i][j] as usize*t+20)/41) as u8}
 }
 out+=&tint(&c.to_string(),p,color);
 }
 out+=body;out+=&" ".repeat(room-body.width());
 if ready{out+=&paint("● ready ",7,color)}
 out+=&rail("│\n");
 };
 if mini{
 let info=if width>=56{format!("{} · {}",middle(&path,19),middle(&model,14))}else{middle(&path,36)};
 row("",&format!(" {info}"),false);row(""," /model    /resume",true)
 }else{
 row("","",false);
 let edge=["    ╱╱       ╲╲    ╱╱   ╱─────╲   ╷╲     ╷","   ╱╱         ╲╲  ╱╱   ╱╱     ╱╱  │ ╲╲   │","  ╱╱           ╲╲╱╱   ╱╱     ╱╱   │  ╲╲  │"," ╱╱             ╱╱   ╱╱     ╱╱    │   ╲╲ │"," ╰───────╱     ╱╱    ╲─────╱      ╵     ╲╵"];
 let lion=["     ╱╲    ╱╲","    ╱  ╲──╱  ╲","    ╲  ◥  ◤  ╱","     ╲  ┬┬  ╱","      ╲─┴┴─╱"];
 if sigil{
 for (a,b) in lion.iter().zip(["L Y O N      /   AI Coding Agent".into(),model,middle(&path,53),"/model           /resume".into(),String::new()]).enumerate(){
 row(&format!("{:18}",b.0),&b.1,a==4)
 }
 }else{
 for (a,b) in edge.iter().zip(["AI Coding Agent".into(),model,middle(&path,26),mode,String::new()]){row(a,&format!("     {b}"),false)}
 }
 row("","",false);if !sigil{row("",&format!("   /model  {}     /resume  {}", crate::t!("选择模型"), crate::t!("恢复会话")),true)}
 }
 // The closing rail ends the banner with its reset ahead of the newline, so the text
 // ends on a row boundary in color as it does without it.
 out+&rail(&format!("╰{}╯","─".repeat(n-2)))+"\n"
}

fn highlight(s:&str,lang:&str,color:bool)->String{
 if !color{return s.into()}
 if lang=="diff"{return paint(s,match s.chars().next(){Some('+')=>7,Some('-')=>9,Some('@')=>4,_=>12},color)}
 static TOKENS:LazyLock<Regex>=LazyLock::new(||Regex::new(r#"//.*|#[^\n]*|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[0-9]+(?:\.[0-9]+)?|[A-Za-z_][A-Za-z_0-9]*"#).unwrap());
 let hash=matches!(lang,"py"|"python"|"bash"|"sh"|"toml"|"shell");
 let mut out=String::new();let mut pos=0;
 for m in TOKENS.find_iter(s){
 out+=&s[pos..m.start()];pos=m.end();
 let v=m.as_str();
 let i=if (hash&&v.starts_with('#'))||(!hash&&v.starts_with("//")){1}
 else if v.starts_with(['"','\'']){7}
 else if v.as_bytes()[0].is_ascii_digit(){8}
 else if "fn let mut use pub impl struct enum match if else while for in loop break continue return as mod const static async await move true false null nil func var type package import go defer range switch case default interface chan map select err def class from and or not is with try except pass lambda None True False self yield elif export function new this extends throw catch of echo then fi do done esac local set source printf exit readonly declare".split_whitespace().any(|k|k==v){10}
 else if s[pos..].starts_with('('){11}
 else if v.as_bytes()[0].is_ascii_uppercase()||matches!(v,"usize"|"i32"|"u64"|"int"|"string"|"bool"|"number"){4}
 else{12};
 out+=&paint(v,i,color)
 }
 out+&s[pos..]
}
/// The columns markdown has at terminal width `w`: two short of the edge, so a
/// block's frame never touches the margin and a 160-column window wraps at 158.
 pub fn cols(w:usize)->usize{w.saturating_sub(2).max(1)}
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyMode { #[default] Clean, Classic }

mod clean;
pub use clean::last_code;

#[derive(Default)]
pub struct Markdown{
 pub mode: CopyMode,
 clean: clean::Layout,
 pending:String,streamed_line:bool,lang:Option<String>,table:Vec<Vec<String>>,heading:usize,callout:Option<(String,usize)>,color:bool,pub density:Density
}
impl Markdown{
 pub fn push(&mut self,text:&str,color:bool,width:usize)->String{
 let text=crate::clean(text);
 if self.mode==CopyMode::Clean{return self.clean.push(&text,width,color,self.density)}
 if self.density.effective(width)==Density::Plain{return text}
 self.color=color;
 let mut out=String::new();
 for part in text.split_inclusive('\n'){
 self.pending.push_str(part.trim_end_matches('\n'));
 if part.ends_with('\n'){
  let line=std::mem::take(&mut self.pending);
  if self.streamed_line{self.streamed_line=false;inline(&mut out,&line.replace('\t',"    "),color);out.push('\n');}
  else{self.emit(&mut out,&line.replace('\t',"    "),width)}
 }else if self.lang.is_none()&&self.table.is_empty(){
  let trimmed=self.pending.trim_start();
  let is_block=trimmed.is_empty()||trimmed.starts_with('#')||trimmed.starts_with('|')||trimmed.starts_with('`')||trimmed.starts_with('>')||trimmed.starts_with('-')||trimmed.starts_with('*')||trimmed.starts_with('+')||trimmed.chars().next().is_some_and(|c|c.is_ascii_digit());
  let has_inline=self.pending.contains('`')||self.pending.contains('*')||self.pending.contains('[');
  if (self.streamed_line&&!has_inline)||(!is_block&&!has_inline&&self.pending.len()>=8){
   let chunk=std::mem::take(&mut self.pending);
   out.push_str(&chunk.replace('\t',"    "));
   self.streamed_line=true;
  }
 }
 }
 out
 }
 pub fn finish(&mut self,width:usize)->String{
 if self.mode==CopyMode::Clean{return std::mem::take(&mut self.clean).finish(width)}
 let mut out=String::new();
 if !self.pending.is_empty(){let s=std::mem::take(&mut self.pending);if self.streamed_line{inline(&mut out,&s.replace('\t',"    "),self.color);}else{self.emit(&mut out,&s.replace('\t',"    "),width)}}
 self.flush(&mut out,width);
 if self.lang.is_some(){self.emit(&mut out,"```",width)}
 *self=Self::default();out
 }
 fn flush(&mut self,out:&mut String,width:usize){
 let rows=std::mem::take(&mut self.table);
 if rows.is_empty(){return}
 if rows.len()<2||!rows[1].iter().all(|s|{let v=s.trim_matches(':');!v.is_empty()&&v.chars().all(|c|c=='-')}){
 for row in rows{*out+=&format!("|{}|\n",row.join(" | "))}return
 }
 let count=rows.iter().map(Vec::len).max().unwrap();
 let mut sizes=vec![0;count];let mut right=vec![false;count];
 for (i,row) in rows.iter().enumerate(){for (j,v) in row.iter().enumerate(){
 if i==1{right[j]=v.ends_with(':')}else{sizes[j]=sizes[j].max(v.width())}
 }}
 let compact=self.density.effective(width)!=Density::Rich;
 let wide=sizes.iter().sum::<usize>()+count*3+1>cols(width);
 let border=|a:&str,b:&str,c:&str|paint(&format!("{a}{}{c}\n",sizes.iter().map(|n|"─".repeat(n+2)).collect::<Vec<_>>().join(b)),0,self.color);
 if !wide&&!compact{*out+=&border("╭","┬","╮")}
 for (i,row) in rows.iter().enumerate(){
 if i==1{if !wide&&!compact{*out+=&border("├","┼","┤")}continue}
 if wide{if i>1{for(j,v)in row.iter().enumerate(){*out+=&format!("{}: {v}\n",rows[0].get(j).map_or("?",String::as_str))}}continue}
 if compact{*out+=&row.join(" | ");out.push('\n');continue}
 let bar=paint("│",0,self.color);*out+=&bar;
 for(j,n)in sizes.iter().enumerate(){
 let v=row.get(j).map_or("",String::as_str);
 let pad=" ".repeat(n-v.width());
 let cell=if right[j]||v.parse::<f64>().is_ok(){format!("{pad}{v}")}else{format!("{v}{pad}")};
 *out+=&format!(" {cell} {bar}")
 }out.push('\n')
 }
 if !wide&&!compact{*out+=&border("╰","┴","╯")}
 }
 fn emit(&mut self,out:&mut String,s:&str,width:usize){
 let w=cols(width).max(8);let rich=self.density.effective(width)==Density::Rich;let color=self.color;
 let line=s.trim();
 if self.lang.is_none()&&line.starts_with('|')&&line.ends_with('|')&&line.len()>1{
 self.table.push(line[1..line.len()-1].split('|').map(|v|v.trim().to_string()).collect());return
 }
 self.flush(out,width);
 if let Some(tag)=line.strip_prefix("```"){
 let end=self.lang.take().is_some();
 if !end{self.lang=Some(tag.split_whitespace().next().unwrap_or("").to_lowercase())}
 if !rich{*out+=s}else if end{*out+=&paint(&format!("╰{}╯","─".repeat(w-2)),0,color)}
 else{let tag=clip(tag.trim(),w-6);*out+=&paint(&format!("╭─ {tag} {}╮","─".repeat(w-5-tag.width())),4,color)}
 }else if let Some(lang)=&self.lang{
 if rich{let mut rest=s;loop{let v=clip(rest,w-4);let pad=" ".repeat(w-4-v.width());let bar=paint("│",0,color);
 *out+=&format!("{bar} {}{pad} {bar}",highlight(v,lang,color));rest=&rest[v.len()..];if rest.is_empty(){break}out.push('\n')}}
 else{*out+=s}
 }else if let Some(q)=s.strip_prefix('>'){
 let q=q.trim_start();
 let mut body=q;
 if let Some((tag,v))=q.strip_prefix("[!").and_then(|x|x.split_once(']')){
 if let Some(i)=match tag{"NOTE"=>Some(4),"TIP"=>Some(7),"IMPORTANT"=>Some(10),"WARNING"=>Some(8),"CAUTION"=>Some(9),_=>None}{
 self.callout=Some((tag.into(),i));body=v.trim_start();if body.is_empty(){return}
 }}
 if let Some((tag,i))=&mut self.callout{
 let label=if rich{format!("│  {tag:10}")}else if tag.is_empty(){String::new()}else{format!("{tag}: ")};
 *out+=&paint(&label,*i,color);*out+=body;tag.clear()
 }else{*out+=&paint(&format!("│ {q}"),1,color)}
 }else{
 self.callout=None;
 let h=s.bytes().take_while(|b|*b==b'#').count();
 if (1..=6).contains(&h)&&s[h..].starts_with(' '){
 let title=&s[h+1..];let mut prefix=String::new();
 if rich{match h{1=>prefix="◆  ".into(),2=>{self.heading+=1;if !title.starts_with(|c:char|c.is_ascii_digit()){prefix=format!("{:02}   ",self.heading)}},3=>prefix="── ".into(),_=>()}}
 *out+=&styled(&paint(&format!("{prefix}{title}"),match h{1=>2,2=>4,3=>3,_=>12},color),"1",color);
 if rich&&h==1{*out+=&paint(&format!("\n{}","─".repeat(w)),0,color)}
 }else if line=="---"{*out+=&paint(&"─".repeat(w),0,color)}
 else if !rich&&line.is_empty(){return}
 else{
 let indent=s.len()-s.trim_start().len();
 let mut body=s;
 if let Some(v)=line.strip_prefix("- ").or_else(||line.strip_prefix("* ")){
 *out+=&" ".repeat(indent);*out+=if indent>0{"├─ "}else{"• "};body=v
 }
 inline(out,body,color);
 }
 }
 out.push('\n')
 }
}

fn inline(out:&mut String,body:&str,color:bool){
 for(i,part)in body.split('`').enumerate(){
 if i%2==1{*out+=&styled(&paint(&format!(" {part} "),11,color),"48;5;236",color)}
 else{for(j,t)in part.split("**").enumerate(){*out+=&styled(t,if j%2==1{"1"}else{""},color)}}
 }
}

#[cfg(test)]
mod tests{
use super::*;
#[test]
fn reasoning_and_error_tiers() {
    for (tier, header, rail, body, badge, red, gutter) in [
        (ColorTier::from_env("truecolor", "xterm-256color"), "38;2;96;165;250", "38;2;100;116;139", "3;38;2;148;163;184", "1;38;2;220;38;38", "38;2;239;68;68", "38;2;190;72;89"),
        (ColorTier::from_env("", "xterm-256color"), "38;5;68", "38;5;67", "3;38;5;103", "1;38;5;203", "38;5;203", "38;5;167"),
        (ColorTier::from_env("", "xterm"), "36", "36", "2;3;36", "1;31", "31", "31"),
    ] {
        assert_eq!(tier.thought("▾ Thinking · 1.0s"), format!("\x1b[{header}m▾ Thinking · 1.0s\x1b[0m"));
        assert_eq!(tier.thinking("  │ ", "why"), format!("\x1b[{rail}m  │ \x1b[0m\x1b[{body}mwhy\x1b[0m"));
        let first = format!("\x1b[{badge}m✗ \x1b[0m\x1b[{red}mfailed\x1b[0m");
        assert_eq!(tier.error("failed"), first);
        assert_eq!(tier.error("failed\r\nretry\n"), format!("{first}\n\x1b[{gutter}m  │ \x1b[0m\x1b[{red}mretry\x1b[0m"));
    }
    let plain = ColorTier::detect(false);
    assert_eq!(plain.thought("▸ Thinking"), "▸ Thinking");
    assert_eq!(plain.thinking("  │ ", "why"), "  │ why");
    assert_eq!(plain.error("bad"), "✗ bad");
    assert_eq!(plain.error("bad\ninput\x1b[2J\n\tline"), "✗ bad\n  │ input[2J\n  │     line");
}
#[test]fn banner_localizes_command_hints(){
use crate::i18n::{self,Lang};
let text={
let _guard=i18n::scoped(Lang::En);
banner(80,false,false,false,"/tmp","m","auto")
};
assert_eq!(i18n::current(),Lang::ZhCn);
assert!(text.contains("/model  select a model"));
assert!(text.contains("/resume  resume session"));
assert!(!text.contains("选择模型")&&!text.contains("恢复会话"));
}
#[test]fn banner_survives_an_absurd_width(){
 // An unbounded width used to overflow the frame's capacity.
 for sigil in [false,true]{let b=banner(usize::MAX,sigil,false,false,"/tmp","model","auto");assert_eq!(b.lines().count(),if sigil{9}else{10});for l in b.lines(){assert_eq!(l.width(),1022,"{l}")}}
}
#[test]fn incremental_markdown(){
let s="# 中文列已对齐\n## 宽度计算\n```rust\nfn cells() { // 中文\n  let x = 42;\n}\n```\n## 回归测试\n| 样本 | 字节数 | 显示列 | 结果 |\n|---|---:|---:|---|\n| Lyon | 4 | 4 | ✓ 通过 |\n| 中文 | 6 | 4 | ✓ 通过 |\n### 验收步骤\n> [!TIP]\n> 使用 /density compact";
let mut a=Markdown::default();let mut b=Markdown::default();a.mode=CopyMode::Classic;b.mode=CopyMode::Classic;
let full=a.push(s,false,76)+&a.finish(76);
let mut pieces=String::new();for c in s.chars(){pieces+=&b.push(&c.to_string(),false,76)}pieces+=&b.finish(76);
assert_eq!(full,pieces);println!("{full}");
for v in ["◆  中文","01   宽度","02   回归","── 验收","╭─ rust","│  TIP","┼"]{assert!(full.contains(v))}
let rows:Vec<_>=full.lines().filter(|l|l.matches('│').count()==5).map(|l|l.match_indices('│').map(|(i,_)|l[..i].width()).collect::<Vec<_>>()).collect();
assert_eq!(rows.len(),3);assert!(rows.windows(2).all(|x|x[0]==x[1]));
}
#[test]fn fences_keep_literal_code(){
let mut md=Markdown::default();md.mode=CopyMode::Classic;assert_eq!(md.push("``",true,40),"");
let s=md.push("`rs\n**x**\n",false,40)+&md.finish(40);
assert!(s.contains("**x**"));assert!(s.contains("╰─"));
}
#[test]fn control_sequences_and_plain_text(){
let mut m=Markdown{density:Density::Plain,..Default::default()};
assert_eq!(m.push("**ok**\x1b[2J\u{9b}\r\x07",true,76),"**ok**[2J");
}
#[test]fn narrow_rules(){
assert_eq!(clip("中a",1),"");assert_eq!(clip("e\u{301}a",1),"e\u{301}");
// The text column follows the edge, never under one, and the wide banner fills
// every width from the smallest wide one to the largest window.
assert_eq!((cols(0),cols(1),cols(2),cols(96),cols(120),cols(240)),(1,1,1,94,118,238));
for w in [20,24,40,56,75,76,96,120,160,240]{for sigil in [false,true]{
let b=banner(w,sigil,false,false,&"中文".repeat(50),"model","auto");if w==40||w==76{println!("{b}")}
assert_eq!(b.lines().count(),if w<40{1}else if w<76{4}else if sigil{9}else{10});
for l in b.lines(){if w>=40{assert_eq!(l.width(),if w<76{40}else{w-2},"{l}")}else{assert!(l.width()<=w)}}
}}
// A compact banner keeps its 40-column frame at any width.
for w in [76,120,240]{for l in banner(w,false,true,false,"/tmp","model","auto").lines(){assert_eq!(l.width(),40)}}
// Every locale's command hints fit the smallest wide banner unclipped.
for lang in crate::i18n::ALL{
let _guard=crate::i18n::scoped(lang);
let b=banner(76,false,false,false,"/tmp","model","auto");
let hints=b.lines().rev().nth(1).unwrap();
assert!(hints.contains("/model")&&hints.contains("/resume"),"{lang:?}: {hints}");
assert!(hints.contains(crate::t!("选择模型"))&&hints.contains(crate::t!("恢复会话")),"{lang:?}: {hints}");
}
}
}
