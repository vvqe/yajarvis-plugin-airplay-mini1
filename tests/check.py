#!/usr/bin/env -S python3 -I
"""Сверяет записанный звук с моментами, когда он должен был прозвучать."""
import sys,re,struct,glob,array
o=sys.argv[1]; log=open(f"{o}/send.log").read()
first,_=map(int,re.search(r"FIRST (\d+) (\d+)",log).groups()); pause=int(re.search(r"PAUSE (\d+)",log)[1]); res,played=map(int,re.search(r"RESUME (\d+) (\d+)",log).groups())
clicks=[]
for p in sorted(glob.glob(f"{o}/fake.*.pcm")):
    t0=float(open(p[:-3]+"t0").read()); a=array.array('h',open(p,'rb').read())[::2]
    i=0
    while i<len(a):
        if abs(a[i])>12000: clicks.append(t0+i/48000); i+=9600
        else: i+=1
pre=1024/44100 # задержка кодировщика AAC
want=[first/1e9+k+pre for k in range(20) if first/1e9+k+pre<pause/1e9]+[res/1e9+k+pre-played/44100 for k in range(20) if k+pre>=played/44100 and k+pre-played/44100<3]
print("щелчков",len(clicks),"ожидалось",len(want))
for w in want:
    c=min(clicks,key=lambda x:abs(x-w)) if clicks else 0
    print(f"ожидали {w-first/1e9:7.3f}  ошибка {1000*(c-w):+8.2f} мс")
