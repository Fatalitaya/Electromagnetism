"""Exercise one or four loaded SimuRail pairs from cee-three-phase-track.js."""
import argparse
import json
import time
from pathlib import Path
from urllib.request import Request, urlopen


def evaluate(port, code):
    payload = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "eval_js", "arguments": {"side": "server", "code": code, "timeout_ms": 20000}}}
    request = Request(f"http://127.0.0.1:{port}/mcp", json.dumps(payload).encode(),
                      {"Content-Type": "application/json"})
    with urlopen(request, timeout=25) as response:
        reply = json.loads(json.load(response)["result"]["content"][0]["text"])
    if not reply["ok"]:
        raise RuntimeError(reply["error"])
    return json.loads(reply["value"])


SCENE = """
var motorContacts=(function(pairs) {
    function type(name) {return Java.loadClass(name);}
    var level=type('net.neoforged.neoforge.server.ServerLifecycleHooks').getCurrentServer().overworld();
    var Pos=type('net.minecraft.core.BlockPos'), clock=type('java.lang.System');
    var Node=type('com.george_vi.electroenergetics.foundation.nodes.InWorldNode');
    var Connection=type('com.george_vi.electroenergetics.foundation.nodes.InWorldNodeConnection');
    var Wire=type('com.george_vi.electroenergetics.simulation.infrastructure.WireData');
    var standard=type('com.george_vi.electroenergetics.CEEWireTypes').STANDARD.get();
    var data=type('com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData').load(level);
    var BranchIds=type('com.electromagnetism.integration.cee.BranchIds');
    function pos(a) {return new Pos(a[0],a[1],a[2]);}
    var cars=pairs.map(function(pair) {
        var a=pair[0],motor=pos(a.motor),front=pos(a.coupler),rear=pos(pair[1].coupler);
        var sources=[2,4,6].map(function(dx) {
            var source=data.deviceSD.getDevice(motor.offset(dx,0,0));
            if (!source) throw Error('Missing phase source');
            return BranchIds.branchId(source,'main');
        });
        if (!level.getBlockEntity(front) || !level.getBlockEntity(rear)) throw Error('Missing coupler');
        var motorDevice=data.deviceSD.getDevice(motor);
        if (!motorDevice) throw Error('Missing motor');
        return {motor:motor,front:front,rear:rear,track:a.track && pos(a.track),
            sources:sources,motorBranches:[0,1,2].map(function(phase){return BranchIds.branchId(motorDevice,'copper/'+phase);})};
    });
    function stamp() {return [Number(level.getGameTime()),Number(clock.nanoTime())/1e6];}
    function change(mode,ids,closed) {
        var begin=stamp();
        ids.forEach(function(i) {
            var car=cars[i],front=level.getBlockEntity(car.front);
            if (mode==='phase') {
                var a=new Node(0,car.motor),b=new Node(0,car.front),link=new Connection(a,b);
                if (closed) data.connect(a,b,Wire.ofLength(standard,4));
                else data.removeConnection(link);
            } else if (mode==='coupler') {
                if (closed) front.setCouplerPartner(car.rear);
                else front.removeCouplerPartner();
            } else {
                // Remove an intervening segment. The feeder lead and both bogeys stay in place.
                var gap=car.track.offset(4,0,0),rail=type('com.simibubi.create.AllBlocks').TRACK.get();
                if (!closed) {
                    if (level.getBlockState(gap).getBlock()!==rail) throw Error('Expected track in gap');
                    level.removeBlock(gap,false);
                } else {
                    if (!level.isEmptyBlock(gap)) throw Error('Occupied rail gap');
                    var st=level.getBlockState(gap.east());
                    level.setBlockAndUpdate(gap,st);
                    rail.setPlacedBy(level,gap,st,null,new (type('net.minecraft.world.item.ItemStack'))(rail.asItem()));
                }
            }
        });
        return JSON.stringify(begin);
    }
    function observe(ids) {
        var r=data.ticker.electromagnetism$nativeProgress().get();
        var selected={},bound=true;
        var samples=ids.map(function(i) {
            var car=cars[i],be=level.getBlockEntity(car.front);
            car.sources.concat(car.motorBranches).forEach(function(id){
                var owner=data.ticker.electromagnetism$solvingDomain(id);
                if (owner.isPresent()) selected[String(owner.get())]=false;
                else bound=false;
            });
            var readings=car.sources.map(function(id){
                var line=data.ticker.electromagnetism$reading(id);
                return line.isPresent()?[Number(line.get().rmsCurrent()),Number(line.get().windowEnd())]:[null,null];
            });
            return [car.rear.equals(be.getCouplerPartner()),Number(level.getBlockEntity(car.motor).getSpeed()),
                readings];
        });
        var rejected=[],otherRejected=[];
        r.domains().forEach(function(domain) {
            var id=String(domain.session()),status=String(domain.diagnostic().status());
            if (id in selected) {
                selected[id]=status==='READY' && domain.tick()===r.tick() && domain.lastCompletedTick()===domain.tick();
                if (status==='REJECTED') rejected.push(id);
            } else if (status==='REJECTED') otherRejected.push(id);
        });
        var ready=bound && Object.keys(selected).every(function(id){return selected[id];});
        return JSON.stringify([stamp(),ready,samples,rejected,otherRejected]);
    }
    return {change:change,observe:observe};
})(PAIRS);JSON.stringify(true)
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cars", type=Path, help="JSON list of the pairs returned by the track scene")
    parser.add_argument("mode", choices=["phase", "coupler", "rail"],
                        help="For rail, wire motor A via bogey stud 0 and the track six blocks east of the site")
    parser.add_argument("--repeat", type=int, default=20)
    parser.add_argument("--port", type=int, default=25585)
    args = parser.parse_args()
    pairs = json.loads(args.cars.read_text(encoding="utf-8-sig"))
    if not pairs or args.repeat < 1:
        parser.error("At least one car and one repetition are required")
    evaluate(args.port, SCENE.replace("PAIRS", json.dumps(pairs)))
    groups = [[i] for i in range(len(pairs))]
    if len(groups) > 1:
        groups.append(list(range(len(pairs))))
    outside = 0
    maximum = [0, 0]
    other_rejected = set()
    for repeat in range(args.repeat):
        for group in groups:
            for closed in (False, True):
                tick, start = evaluate(args.port, f"motorContacts.change({json.dumps(args.mode)},{group},{json.dumps(closed)})")
                next_ms = None
                while True:
                    (now, ms), ready, samples, rejected, others = evaluate(args.port, f"motorContacts.observe({group})")
                    other_rejected.update(others)
                    if now > tick and next_ms is None:
                        next_ms = ms - start
                    if rejected:
                        raise RuntimeError(f"Candidate rejected after {args.mode} at tick {now}: {rejected}")
                    settled = all(all(amps is not None and end is not None and abs(end-now*.05) < .052
                                      for amps, end in phases)
                                  and all(amps > .001 for amps, _ in phases[1:])
                                  and (phases[0][0] > .001 and abs(rpm) > 0 if closed else phases[0][0] < 1e-5)
                                  and (args.mode != "coupler" or paired == closed)
                                  for paired, rpm, phases in samples)
                    if ready and next_ms is not None and now >= tick+3 and settled:
                        break
                    # Create and SimuRail reacquire a rebuilt graph on game ticks.
                    # Measure the first advancing tick independently of wheel recovery.
                    if now-tick > 100 or ms-start > 60000:
                        raise RuntimeError(f"{args.mode} closed={closed} cars={group} failed to settle: "
                                           f"{samples}, fixture_domains_ready={ready}, other_rejected={sorted(other_rejected)}")
                    time.sleep(.015)
                maximum[closed] = max(maximum[closed], next_ms)
                if next_ms > 1000:
                    outside += 1
                    print(f"Exceeded 1 s at tick {tick}, cars {group}, closed={closed}, {next_ms:.1f} ms", flush=True)
        print(json.dumps(dict(mode=args.mode, repetitions=repeat+1, max_open_ms=maximum[0],
                              max_close_ms=maximum[1], outside_limit=outside, other_rejected=sorted(other_rejected))), flush=True)
    return int(outside != 0)


if __name__ == "__main__":
    raise SystemExit(main())
