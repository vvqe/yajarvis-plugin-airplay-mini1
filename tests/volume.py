"""Двигает ползунок во время игры: python volume.py <файл> <адрес> <проценты через запятую>"""
import asyncio,sys,time
import pyatv
from pyatv.conf import AppleTV,ManualService
from pyatv.const import Protocol
from pyatv.storage.memory_storage import MemoryStorage
from pyatv.settings import AirPlayVersion
F="0x401BC200,0x1C340"
async def main():
    c=AppleTV(sys.argv[2],"t")
    c.add_service(ManualService("t",Protocol.RAOP,7000,{"ft":F,"et":"0,1","cn":"0,1","tp":"UDP","ch":"2","ss":"16","sr":"44100","md":"0,1,2"}))
    c.add_service(ManualService("t2",Protocol.AirPlay,7000,{"features":F,"flags":"0x4","model":"YaJarvis1,1"}))
    st=MemoryStorage();(await st.get_settings(c)).protocols.raop.protocol_version=AirPlayVersion.V2
    a=await pyatv.connect(c,asyncio.get_running_loop(),storage=st)
    t=asyncio.create_task(a.stream.stream_file(sys.argv[1]));await asyncio.sleep(4)
    for v in sys.argv[3].split(","):
        await a.audio.set_volume(float(v));print(f"{time.time()%1000:.2f} ползунок {v}",flush=True);await asyncio.sleep(2.5)
    t.cancel();await asyncio.gather(*a.close())
asyncio.run(main())
