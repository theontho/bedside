import os,re,sys,subprocess
# Source, test and total code lines per port (non-blank, non-comment). Usage: loc.py [REPO]
R=sys.argv[1] if len(sys.argv)>1 else os.path.abspath(os.path.join(os.path.dirname(__file__),'..','..'))
EXT={'.zig','.rs','.c','.h','.cpp','.hpp','.cc','.odin','.go','.nim','.swift','.m','.py','.ts','.java','.cs','.kt','.lisp','.asd'}
# Build scripts are not counted (build.zig is outside zig/src, Makefiles and
# build.sh have no listed extension): the same for build.gradle.kts
# (.kts is not listed) and the Lisp port's build.lisp.
SKIPF={'build.lisp'}
SKIPD={'node_modules','.build','zig-cache','.zig-cache','target','build','__pycache__','.mypy_cache','zig-out','original','packaging','docs','fixtures','.git','.gradle','.kotlin','obj','bin'}
def lisp_code_lines(lines):
    # Lisp: ';' line comments and '#| |#' block comments ('#' starts code)
    out=[];inblk=False
    for l in lines:
        s=l.strip()
        if inblk:
            if '|#' in s: inblk=False
            continue
        if not s or s.startswith(';'): continue
        if s.startswith('#|'):
            if '|#' not in s: inblk=True
            continue
        out.append(l)
    return out
def code_lines(lines):
    # non-blank, not a pure comment line (//, #, --, /* */ handled approx)
    out=[];inblk=False
    for l in lines:
        s=l.strip()
        if inblk:
            if '*/' in s: inblk=False
            continue
        if not s: continue
        if s.startswith('/*'):
            if '*/' not in s: inblk=True
            continue
        if s.startswith(('//','#','*')) and not s.startswith(('#[','#!','#include','#define','#if','#else','#endif','#import','#pragma','#undef','#elif','#error')): continue
        out.append(l)
    return out
def inline_tests(path,lines):
    # returns count of code lines inside inline test blocks (zig: top-level test; rust: #[cfg(test)] item)
    n=0;i=0
    while i<len(lines):
        l=lines[i]
        start = (path.endswith('.zig') and re.match(r'^test\b',l)) or (path.endswith('.rs') and re.match(r'^\s*#\[cfg\(test\)\]',l))
        if not start: i+=1; continue
        depth=0;seen=False;j=i
        while j<len(lines):
            depth+=lines[j].count('{')-lines[j].count('}')
            if '{' in lines[j]: seen=True
            if seen and depth<=0: break
            if not seen and path.endswith('.rs') and lines[j].rstrip().endswith(';') and j>i: break
            j+=1
        n+=len(code_lines(lines[i:j+1])); i=j+1
    return n
def is_test(rel):
    b=os.path.basename(rel); parts=rel.split('/')
    return any(p in ('tests','test','Tests','testdata','fuzz') for p in parts) or b.startswith(('test_','fuzz')) or re.search(r'(_test\.(go|odin|zig)|\.test\.ts|^tests?\.odin)$',b)
ports=[('Zig','testlangs/zig/src',None),('Rust','testlangs/rust',None),('C','testlangs/c',None),('C++','testlangs/cpp',None),('Odin','testlangs/odin',None),('Go','testlangs/go',None),('Nim','testlangs/nim',None),('Swift','testlangs/swift',None),('Objective-C','testlangs/objc',None),('Python','testlangs/python',None),('TypeScript','testlangs/ts',None),('Java','testlangs/java',None),('C#','testlangs/csharp',None),('Kotlin','testlangs/kotlin',None),('Common Lisp','testlangs/lisp',None)]
for name,d,_ in ports:
    base=os.path.join(R,d); src=tst=0
    roots=[base] if d!='src' else [os.path.join(R,'src')]
    if d=='src' and os.path.isdir(os.path.join(R,'tests')): roots.append(os.path.join(R,'tests'))
    for root in roots:
        for dp,dn,fn in os.walk(root):
            dn[:]=[x for x in dn if x not in SKIPD]
            for f in fn:
                if os.path.splitext(f)[1] not in EXT or f in SKIPF: continue
                p=os.path.join(dp,f); rel=os.path.relpath(p,base)
                lines=open(p,errors='replace').read().split('\n')
                c=len(lisp_code_lines(lines) if f.endswith(('.lisp','.asd')) else code_lines(lines))
                if is_test(rel) or (d=='src' and root.endswith('/tests')): tst+=c
                else:
                    it=inline_tests(p,lines); tst+=it; src+=c-it
    print(f"{name}\t{src}\t{tst}\t{src+tst}")
