// Origin is the position of the broadcast antenna in the overworld. All offsets are in blocks.
// connect on a later tick after setup. start selects the 50 Hz generator; input-normal selects the mic.
// wired selects a direct RF cable; wireless selects antenna feeds. open/close switch the TX feed.
(function () {
    var action = typeof ceeSceneAction === 'undefined' ? 'observe' : ceeSceneAction;
    if (typeof ceeSceneOrigin === 'undefined') throw new Error('Specify -Origin x,y,z at device height');
    if (['layout','setup','connect','start','stop','input-normal','open','close','wired','wireless','reverse','forward','amplify','bias-off','rc-long','rc-normal','rx-off','rx-on','mute','observe'].indexOf(action) < 0)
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
        broadcast:part(em+'antenna',0,0,2), tx:part(em+'radio_transmitter',0,-3,6),
        microphone:part(em+'microphone',3,-3,2), txPower:part(battery,-3,-3,2),
        pilot:part(em+'signal_generator',0,-6,2),
        receive:part(em+'antenna',8,0,2), rx:part(em+'radio_receiver',8,-3,6),
        rxPower:part(battery,11,-3,2),
        detector:part('electroenergetics:diode',8,-6,2), cap:part('electroenergetics:capacitor',11,-6,2),
        load:part('electroenergetics:creative_resistor',11,-9,2), scope:part(em+'oscilloscope',8,-9,2)
    };
    // Common-emitter microphone preamplifier with switchable base bias.
    var cee='electroenergetics:';
    items.npn=part(em+'npn_transistor',-3,-7,3);
    items.baseTop=part(cee+'creative_resistor',-6,-5,2);
    items.baseBottom=part(cee+'creative_resistor',-6,-8,2);
    items.collector=part(cee+'creative_resistor',-3,-10,2);
    items.emitter=part(cee+'creative_resistor',-6,-11,2);
    items.inputCap=part(cee+'capacitor',0,-9,2);
    items.outputCap=part(cee+'capacitor',3,-9,2);
    var names = Object.keys(items), report = {action:action, tick:Number(level.getGameTime()),
        modVersion:String(mods.getModContainerById('electromagnetism').get().getModInfo().getVersion()),
        positions:{}, directBlocks:8};
    function device(name) { return data.deviceSD.getDevice(items[name].at); }
    function present(name) { return level.getBlockState(items[name].at).is(items[name].block); }
    var floor = block('minecraft:smooth_stone').defaultBlockState();
    var examplesOccupied = [];
    names.forEach(function(name) {
        var p = items[name].at;
        report.positions[name] = [p.getX(),p.getY(),p.getZ()];
        // Floor and backing for wall-mounted devices. The antenna span needs no built corridor.
        [p,p.below(),p.south()].forEach(function(q) {
            if (level.isOutsideBuildHeight(q) || !level.isLoaded(q)) throw new Error('Outside loaded build area '+q);
            if (!level.isEmptyBlock(q)) examplesOccupied.push(String(q));
        });
    });
    report.emptySite = examplesOccupied.length === 0;
    // Reject alternative wireless paths in the comparison, including another transmitter sharing a fixture antenna.
    report.interference = [];
    var Antenna = Java.loadClass('com.electromagnetism.content.instruments.AntennaDevice');
    var iter = data.deviceSD.getDevices().iterator();
    while (iter.hasNext()) {
        var d = iter.next();
        if (names.some(function(n){return d.pos.equals(items[n].at);})) continue;
        if (d instanceof Antenna && ['broadcast','receive'].some(function(n) {
            return d.pos.distSqr(items[n].at) <= 256*256;
        })) report.interference.push(String(d.pos));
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
        device('cap').capacitance=3.3e-8;
        var ohms={load:10000,baseTop:100000,baseBottom:18000,collector:4700,emitter:1000};
        Object.keys(ohms).forEach(function(name){level.getBlockEntity(items[name].at).setResistance(ohms[name]);});
        device('inputCap').capacitance=1e-6;
        device('outputCap').capacitance=1e-6;
    }
    names.forEach(function(name) {
        if (!present(name) || !device(name)) throw new Error('Missing or replaced '+name+' at '+items[name].at);
    });
    var wires = [], used = {};
    var Connection = Java.loadClass('com.george_vi.electroenergetics.foundation.nodes.InWorldNodeConnection');
    function link(group, left, l, right, r) {
        var a=new Node(l,items[left].at), b=new Node(r,items[right].at);
        if (data.isConnected(a,b)) {
            used[left+l] = (used[left+l] || 0)+1;
            used[right+r] = (used[right+r] || 0)+1;
        }
        wires.push({group:group,a:a,b:b,length:Math.ceil(Math.sqrt(items[left].at.distSqr(items[right].at)))+1});
    }
    function pair(group,left,l,right,r) {
        link(group,left,l,right,r); link(group,left,l+1,right,r+1);
    }
    link('amp','txPower',0,'collector',0);
    link('amp','collector',1,'npn',1);
    link('amp','npn',2,'emitter',0);
    link('amp','emitter',1,'txPower',1);
    link('bias','txPower',0,'baseTop',0);
    link('amp','baseTop',1,'npn',0);
    link('amp','npn',0,'baseBottom',0);
    link('amp','baseBottom',1,'txPower',1);
    link('amp','microphone',0,'inputCap',0);
    link('amp','microphone',1,'txPower',1);
    link('amp','inputCap',1,'npn',0);
    link('amp','npn',1,'outputCap',0);
    link('amp','outputCap',1,'tx',2);
    link('amp','txPower',1,'tx',3);
    pair('load','load',0,'cap',0);
    pair('load','scope',0,'cap',0);
    link('load','rx',5,'cap',1);
    link('forward','rx',4,'detector',1);
    link('forward','detector',0,'cap',0);
    link('reverse','rx',4,'detector',0);
    link('reverse','detector',1,'cap',0);
    pair('supply','txPower',0,'tx',0);
    pair('supply','rxPower',0,'rx',0);
    pair('pilot','pilot',0,'tx',2);
    pair('mic','microphone',0,'tx',2);
    pair('feed','tx',4,'broadcast',0);
    pair('receive','rx',4,'receive',0);
    pair('direct','tx',4,'rx',4);
    if (action !== 'setup') names.forEach(function(name) {
        for (var pin=0; pin<items[name].pins; pin++) {
            var node = new Node(pin,items[name].at);
            if (!data.hasNode(node)) throw new Error('Wait for device registration: '+node);
            if (data.getConnections(node).size() !== (used[name+pin] || 0))
                throw new Error('Unexpected wiring at '+node);
        }
    });
    function setGroup(group,on) {
        wires.filter(function(w){return w.group===group;}).forEach(function(w){
            if (data.isConnected(w.a,w.b)===on) return;
            if (on) data.connect(w.a,w.b,Wire.ofLength(Types.STANDARD.get(),w.length));
            else data.removeConnection(new Connection(w.a,w.b));
            if (data.isConnected(w.a,w.b)!==on) throw new Error('Wire change failed: '+group);
        });
    }
    function complete(group) {
        return wires.filter(function(w){return w.group===group;}).every(function(w){return data.isConnected(w.a,w.b);});
    }
    if (action==='connect') { setGroup('supply',true); setGroup('load',true); }
    if (action==='connect' || action==='reverse' || action==='forward') {
        setGroup('forward',false); setGroup('reverse',false);
        setGroup(action==='reverse'?'reverse':'forward',true);
    }
    if (action==='connect' || action==='wireless') {
        setGroup('direct',false); setGroup('receive',true); setGroup('feed',true);
    }
    if (action==='wired') {
        setGroup('feed',false); setGroup('receive',false); setGroup('direct',true);
    }
    if (action==='open') setGroup('feed',false);
    if (action==='close') setGroup('feed',true);
    var generator=level.getBlockEntity(items.pilot.at);
    if (action==='start' || action==='input-normal' || action==='amplify') {
        if (!complete('supply')) throw new Error('Connect both station supplies first');
        var pilot=action==='start';
        setGroup('mic',false); setGroup('pilot',false);
        setGroup('bias',false); setGroup('amp',false);
        if (action==='amplify') { setGroup('amp',true); setGroup('bias',true); }
        else setGroup(pilot?'pilot':'mic',true);
        generator.adjust(8);
        if (generator.settings().enabled()!==pilot) generator.adjust(7);
        power('rxPower',12,0); power('txPower',12,0);
    }
    if (action==='bias-off') setGroup('bias',false);
    if (action==='rx-off' || action==='rx-on') power('rxPower',action==='rx-on'?12:0,0);
    if (action==='rc-long' || action==='rc-normal') device('cap').capacitance=action==='rc-long'?3.3e-6:3.3e-8;
    if (action==='mute') { setGroup('mic',false); setGroup('pilot',false); setGroup('bias',false); setGroup('amp',false); }
    if (action==='stop') {
        power('txPower',0,0); power('rxPower',0,0);
        if (generator.settings().enabled()) generator.adjust(7);
    }
    if (action !== 'observe') { data.deviceSD.setDirty(); data.setDirty(); }
    report.wired=complete('supply'); report.feedConnected=complete('feed');
    report.pilotConnected=complete('pilot') && generator.settings().enabled();
    report.direct=complete('direct');
    report.txHz = Number(device('tx').carrierHz); report.rxHz = Number(device('rx').carrierHz);
    report.supplyHz = Number(device('txPower').acFrequency);
    report.supplyVolts = Number(device('txPower').voltage);
    report.microphoneHasFrame = Boolean(device('microphone').audioAvailable);
    var be = level.getBlockEntity(items.rx.at), samples = be.samples();
    var count=640, real=0, imag=0, previous=null;
    report.fresh = !be.observationsStale(); report.pilotPeakVolts = null;
    report.windowEnd = samples.isEmpty() ? null : Number(samples.get(samples.size()-1).timeSeconds());
    // 640 consecutive 16 kHz samples contain two cycles of the 50 Hz pilot.
    if (report.fresh && samples.size() >= count) {
        var j=0;
        for (; j<count; j++) {
            var sample=samples.get(samples.size()-count+j), t=Number(sample.timeSeconds());
            if (!sample.value().isPresent() || previous !== null && Math.abs(t-previous-1/16000)>1e-8) break;
            previous=t;
            var angle=2*Math.PI*50*j/16000, v=sample.value().getAsDouble();
            real+=v*Math.cos(angle); imag+=v*Math.sin(angle);
        }
        if (j===count) report.pilotPeakVolts=2*Math.sqrt(real*real+imag*imag)/count;
    }
    var detector=level.getBlockEntity(items.scope.at), trace=detector.samples(), sum=0;
    report.detectorMeanVolts=null;
    if (!detector.observationsStale() && trace.size()>=count) {
        var valid=true;
        for (var k=trace.size()-count;k<trace.size();k++) {
            var point=trace.get(k).value(); if (!point.isPresent()) { valid=false; break; }
            sum+=point.getAsDouble();
        }
        if (valid && report.windowEnd===Number(trace.get(trace.size()-1).timeSeconds())) report.detectorMeanVolts=sum/count;
    }
    report.status=String(data.ticker.electromagnetism$nativeStatus());
    report.blockers=String(data.ticker.electromagnetism$inspectInputs().blockers());
    return JSON.stringify(report);
})();
