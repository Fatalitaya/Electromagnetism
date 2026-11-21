// Origin is the position of the broadcast antenna in the overworld. All offsets are in blocks.
// setup, connect (later tick), start (400 Hz pilot), or input-normal (DC + game microphone).
// open removes only the unwired relay antenna; close reinstalls it. Observe after each change.
(function () {
    var action = typeof ceeSceneAction === 'undefined' ? 'observe' : ceeSceneAction;
    if (typeof ceeSceneOrigin === 'undefined') throw new Error('Specify -Origin x,y,z at device height');
    if (['layout','setup','connect','start','stop','input-normal','open','close','observe'].indexOf(action) < 0)
        throw new Error('Unknown radio action ' + action);
    var Pos = Java.loadClass('net.minecraft.core.BlockPos');
    var Registry = Java.loadClass('net.minecraft.core.registries.BuiltInRegistries');
    var Id = Java.loadClass('net.minecraft.resources.ResourceLocation');
    var Node = Java.loadClass('com.george_vi.electroenergetics.foundation.nodes.InWorldNode');
    var Wire = Java.loadClass('com.george_vi.electroenergetics.simulation.infrastructure.WireData');
    var Types = Java.loadClass('com.george_vi.electroenergetics.CEEWireTypes');
    var Scroll = Java.loadClass('com.simibubi.create.foundation.blockEntity.behaviour.scrollValue.ScrollValueBehaviour');
    var Stack = Java.loadClass('net.minecraft.world.item.ItemStack');
    var level = Java.loadClass('net.neoforged.neoforge.server.ServerLifecycleHooks').getCurrentServer().overworld();
    var data = Java.loadClass('com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData').load(level);
    var mods = Java.loadClass('net.neoforged.fml.ModList').get();
    var em = 'electromagnetism:', battery = 'electroenergetics:creative_battery';
    function pos(x,z) { return new Pos(ceeSceneOrigin[0]+x, ceeSceneOrigin[1], ceeSceneOrigin[2]+z); }
    function block(id) {
        var key = Id.parse(id);
        if (!Registry.BLOCK.containsKey(key)) throw new Error('Missing block ' + id);
        return Registry.BLOCK.get(key);
    }
    function part(id,x,z,pins) { return {block:block(id), at:pos(x,z), pins:pins}; }
    var items = {
        broadcast:part(em+'antenna',0,0,2), tx:part(em+'radio_transmitter',0,-3,2),
        microphone:part(em+'microphone',3,-3,2), txPower:part(battery,-3,-3,2),
        relay:part(em+'antenna',132,0,2),
        receive:part(em+'antenna',264,0,2), rx:part(em+'radio_receiver',264,-3,4),
        rxPower:part(battery,261,-3,2)
    };
    var names = Object.keys(items), report = {action:action, tick:Number(level.getGameTime()),
        modVersion:String(mods.getModContainerById('electromagnetism').get().getModInfo().getVersion()),
        positions:{}, hopBlocks:[132,132], directBlocks:264};
    function device(name) { return data.deviceSD.getDevice(items[name].at); }
    function present(name) { return level.getBlockState(items[name].at).is(items[name].block); }
    var floor = block('minecraft:smooth_stone').defaultBlockState();
    var examplesOccupied = [];
    names.forEach(function(name) {
        var p = items[name].at;
        report.positions[name] = [p.getX(),p.getY(),p.getZ()];
        // Floor and backing for wall-mounted devices. The two radio hops need no built corridor.
        [p,p.below(),p.south()].forEach(function(q) {
            if (level.isOutsideBuildHeight(q) || !level.isLoaded(q)) throw new Error('Outside loaded build area '+q);
            if (!level.isEmptyBlock(q)) examplesOccupied.push(String(q));
        });
    });
    report.emptySite = examplesOccupied.length === 0;
    // Reject alternative wireless paths in the comparison, including another transmitter sharing a fixture antenna.
    report.interference = [];
    var Antenna = Java.loadClass('com.electromagnetism.content.instruments.AntennaDevice');
    var Radio = Java.loadClass('com.electromagnetism.content.instruments.RadioDevice');
    var Microphone = Java.loadClass('com.electromagnetism.content.instruments.MicrophoneDevice');
    var iter = data.deviceSD.getDevices().iterator();
    while (iter.hasNext()) {
        var d = iter.next();
        if (names.some(function(n){return d.pos.equals(items[n].at);})) continue;
        if ((d instanceof Antenna || d instanceof Radio) && ['broadcast','relay','receive'].some(function(n) {
            return d.pos.distSqr(items[n].at) <= (d instanceof Antenna ? 256*256 : 16);
        }) || d instanceof Microphone && d.pos.distSqr(items.tx.at) <= 16) report.interference.push(String(d.pos));
    }
    if (action === 'layout') return JSON.stringify(report);
    function place(name) {
        var i = items[name], state = i.block.defaultBlockState();
        if (!level.setBlockAndUpdate(i.at,state)) throw new Error('Placement failed '+name);
        var placer = Java.loadClass('net.neoforged.neoforge.common.util.FakePlayerFactory').getMinecraft(level);
        i.block.setPlacedBy(level,i.at,state,placer,new Stack(i.block.asItem()));
        if (!device(name)) throw new Error('Device did not register '+name);
    }
    function power(name,volts,hz) {
        var be = level.getBlockEntity(items[name].at), d = device(name);
        be.getBehaviour(Scroll.TYPE).setValue(volts*1000);
        d.voltage = volts; d.acFrequency = hz; d.phaseOffset = 0;
        be.setChanged(); be.sendData();
    }
    if (action === 'setup') {
        if (!report.emptySite) throw new Error('Occupied site at '+examplesOccupied[0]);
        if (report.interference.length) throw new Error('Nearby radio devices: '+report.interference.join(', '));
        names.forEach(function(name) {
            var p = items[name].at;
            level.setBlockAndUpdate(p.below(),floor); level.setBlockAndUpdate(p.south(),floor);
            place(name);
        });
        power('txPower',0,0); power('rxPower',0,0);
    }
    names.forEach(function(name) {
        if (name === 'relay' && level.isEmptyBlock(items.relay.at)) return;
        if (!present(name) || !device(name)) throw new Error('Missing or replaced '+name+' at '+items[name].at);
    });
    var wires = [], used = {};
    ['tx','rx'].forEach(function(name) {
        for (var pin=0; pin<2; pin++) {
            var a = new Node(pin,items[name+'Power'].at), b = new Node(pin,items[name].at);
            var connected = data.isConnected(a,b);
            if (connected) { used[name+pin]=1; used[name+'Power'+pin]=1; }
            wires.push({a:a,b:b,connected:connected});
        }
    });
    if (action !== 'setup') names.forEach(function(name) {
        if (!present(name)) return;
        for (var pin=0; pin<items[name].pins; pin++) {
            var node = new Node(pin,items[name].at);
            if (!data.hasNode(node)) throw new Error('Wait for device registration: '+node);
            if (data.getConnections(node).size() !== (used[name+pin] || 0))
                throw new Error('Unexpected wiring at '+node);
        }
    });
    if (action === 'connect') wires.forEach(function(w) {
        if (!w.connected) {
            data.connect(w.a,w.b,Wire.ofLength(Types.STANDARD.get(),4));
            if (!data.isConnected(w.a,w.b)) throw new Error('Wire refused '+w.a+' -> '+w.b);
            w.connected=true;
        }
    });
    report.wired = wires.every(function(w){return w.connected;});
    if (action === 'start' || action === 'input-normal') {
        if (!report.wired) throw new Error('Connect both station supplies first');
        power('rxPower',12,0);
        power('txPower',12,action === 'start' ? 400 : 0);
    }
    if (action === 'stop') { power('txPower',0,0); power('rxPower',0,0); }
    if (action === 'open' && present('relay')) {
        if (device('relay').radiationResistance !== 50 || device('relay').couplingCapacitance !== 1e-6)
            throw new Error('Relay antenna has custom settings');
        if (!level.removeBlock(items.relay.at,false)) throw new Error('Could not remove relay antenna');
    }
    if (action === 'close' && !present('relay')) place('relay');
    if (action !== 'observe') { data.deviceSD.setDirty(); data.setDirty(); }
    report.relayInstalled = present('relay');
    report.txHz = Number(device('tx').carrierHz); report.rxHz = Number(device('rx').carrierHz);
    report.supplyHz = Number(device('txPower').acFrequency);
    report.supplyVolts = Number(device('txPower').voltage);
    report.microphoneHasFrame = Boolean(device('microphone').audioAvailable);
    var be = level.getBlockEntity(items.rx.at), samples = be.samples();
    var count=800, real=0, imag=0, previous=null;
    report.fresh = !be.observationsStale(); report.pilotPeakVolts = null;
    report.windowEnd = samples.isEmpty() ? null : Number(samples.get(samples.size()-1).timeSeconds());
    // 800 consecutive 16 kHz samples contain exactly 20 cycles of the 400 Hz pilot.
    if (report.fresh && samples.size() >= count) {
        var j=0;
        for (; j<count; j++) {
            var sample=samples.get(samples.size()-count+j), t=Number(sample.timeSeconds());
            if (!sample.value().isPresent() || previous !== null && Math.abs(t-previous-1/16000)>1e-8) break;
            previous=t;
            var angle=2*Math.PI*400*j/16000, v=sample.value().getAsDouble();
            real+=v*Math.cos(angle); imag+=v*Math.sin(angle);
        }
        if (j===count) report.pilotPeakVolts=2*Math.sqrt(real*real+imag*imag)/count;
    }
    report.status=String(data.ticker.electromagnetism$nativeStatus());
    report.blockers=String(data.ticker.electromagnetism$inspectInputs().blockers());
    return JSON.stringify(report);
})();
