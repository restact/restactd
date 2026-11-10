import json,sys
txt=open(sys.argv[1]).read(); dec=json.JSONDecoder(); i=0
while i<len(txt):
    while i<len(txt) and txt[i].isspace(): i+=1
    if i>=len(txt): break
    o,i=dec.raw_decode(txt,i)
    req=o.get("event",{}).get("request",{}); url=req.get("url","").split(".dev")[-1]
    exc=[e.get("message","")[:80] for e in o.get("exceptions",[])]
    print(f'{o.get("outcome"):<14} cpu {o.get("cpuTime")!s:>6} ms  wall {o.get("wallTime")!s:>6} ms  {url:<60} {exc if exc else ""}')
