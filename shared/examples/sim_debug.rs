use diff_san_shared::diff::SequenceMatcher;
fn toks(s: &str) -> Vec<String> { s.chars().map(|c| c.to_string()).collect() }
fn main() {
    let pairs = [("line one","second"),("new tail","brand new"),("line one","brand new"),("second","line one")];
    for (a,b) in pairs {
        let av = toks(a); let bv = toks(b);
        let sm = SequenceMatcher::new(&bv);
        println!("{:?} vs {:?}: ratio={} blocks={:?} longest={:?}", a, b, SequenceMatcher::ratio(&av,&bv), sm.matching_blocks(&av,bv.len()), sm.find_longest_match(&av,0,av.len(),0,bv.len()));
    }
}
