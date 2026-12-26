"""Независимый отправитель pyatv: python pyatv_send.py <1|2> <порт> <файл> [адрес]"""
import asyncio,sys
import pyatv
from pyatv.conf import AppleTV,ManualService
from pyatv.const import Protocol
from pyatv.interface import MediaMetadata
v,port,file=sys.argv[1],int(sys.argv[2]),sys.argv[3]; addr=sys.argv[4] if len(sys.argv)>4 else "127.0.0.1"
async def main():
    loop=asyncio.get_running_loop()
    c=AppleTV(addr,"test")
    if v=="1": p={"et":"0,1","cn":"0,1","tp":"UDP","ch":"2","ss":"16","sr":"44100","md":"0,1,2"}
    else: import os; p={"ft":os.environ["FEATURES"],"et":"0,1,4","cn":"0,1,2","tp":"UDP","ch":"2","ss":"16","sr":"44100","md":"0,1,2"}
    c.add_service(ManualService("test",Protocol.RAOP,port,p))
    if v=="2":
        import os
        c.add_service(ManualService("test2",Protocol.AirPlay,port,{"features":os.environ["FEATURES"],"flags":"0x4","model":os.environ.get("MODEL","YaJarvis1,1")}))
    from pyatv.storage.memory_storage import MemoryStorage
    from pyatv.settings import AirPlayVersion
    st=MemoryStorage(); (await st.get_settings(c)).protocols.raop.protocol_version=AirPlayVersion.V2 if v=="2" else AirPlayVersion.V1
    a=await pyatv.connect(c,loop,storage=st)
    try:
        await a.stream.stream_file(file,metadata=MediaMetadata(title="Track",artist="Band",album="Album",duration=6))
    finally:
        await asyncio.gather(*a.close())
asyncio.run(main())
