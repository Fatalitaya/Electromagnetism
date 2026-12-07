// Direct-fed control for cee-rail-contacts.js. Use one -Origin per motor.
// Three 2:1 reductions drive an encased fan. Each phase lead and each neutral wire is 8 m.
// To run four motors on one feeder, supply the same -SupplyOrigin (battery A)
// to each connect. For independent circuits omit -SupplyOrigin.
// For a coupled stand, use the front and rear coupler storage positions as
// -ContactOrigin and -ReturnOrigin. For rail feed, first stop the existing wiring,
// select -Fixture simurail-bogey, and use the front bogey and the rail block six
// blocks east of the stand origin. Run connect on a later tick.
// Forward sets A/B/C to 0/120/240 degrees. Reverse exchanges B and C.
(function () {
    function type(name) { return Java.loadClass(name); }
    var server = type('net.neoforged.neoforge.server.ServerLifecycleHooks').getCurrentServer();
    var level = server.overworld(), Pos = type('net.minecraft.core.BlockPos');
    var data = type('com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData').load(level);
    var Node = type('com.george_vi.electroenergetics.foundation.nodes.InWorldNode');
    var Connection = type('com.george_vi.electroenergetics.foundation.nodes.InWorldNodeConnection');
    var Wire = type('com.george_vi.electroenergetics.simulation.infrastructure.WireData');
    var standard = type('com.george_vi.electroenergetics.CEEWireTypes').STANDARD.get();
    if (typeof ceeSceneOrigin==='undefined') throw new Error('Supply -Origin at the motor');
    var motor = new Pos(ceeSceneOrigin[0], ceeSceneOrigin[1], ceeSceneOrigin[2]);
    var local = typeof ceeSupplyOrigin === 'undefined';
    var supply = local ? motor.offset(2,0,0) : new Pos(ceeSupplyOrigin[0],ceeSupplyOrigin[1],ceeSupplyOrigin[2]);
    var battery = 'electroenergetics:creative_battery', motorId = 'electromagnetism:three_phase_motor';
    var parts = [[motor,motorId,'[facing=north]']];
    for (var stage=0;stage<3;stage++) {
        parts.push([motor.offset(-stage,stage,-stage-1),'create:cogwheel','[axis=z]']);
        parts.push([motor.offset(-stage-1,stage+1,-stage-1),'create:large_cogwheel','[axis=z]']);
    }
    parts.push([motor.offset(-3,3,-4),'create:encased_fan','[facing=north]']);
    var contact, back;
    if (typeof ceeContactOrigin !== 'undefined' || typeof ceeReturnOrigin !== 'undefined') {
        if (typeof ceeContactOrigin === 'undefined' || typeof ceeReturnOrigin === 'undefined')
            throw new Error('Select both contact and return terminals');
        contact=new Pos(ceeContactOrigin[0],ceeContactOrigin[1],ceeContactOrigin[2]);
        back=new Pos(ceeReturnOrigin[0],ceeReturnOrigin[1],ceeReturnOrigin[2]);
    }
    var wires = [], phases = [];
    for (var i=0;i<3;i++) {
        var pos = supply.offset(2*i,0,0);
        if (local) parts.push([pos,battery,'[ac=true]']);
        phases.push(pos);
        if (contact && i===0) {
            wires.push([new Node(0,motor),new Node(0,contact),4]);
            wires.push([new Node(0,back),new Node(0,pos),4]);
        } else wires.push([new Node(i,motor),new Node(0,pos),8]);
        if (local && i>0) wires.push([new Node(1,pos),new Node(1,supply)]);
    }
    function block(at) { return String(type('net.minecraft.core.registries.BuiltInRegistries').BLOCK.getKey(level.getBlockState(at).getBlock())); }
    parts.forEach(function (p) {
        if (!level.isLoaded(p[0])) throw new Error('Unloaded site ' + p[0]);
        if (ceeSceneAction==='setup' && !level.isEmptyBlock(p[0])) throw new Error('Occupied site ' + p[0]);
        if (['observe','setup'].indexOf(ceeSceneAction)<0 && block(p[0])!==p[1]) throw new Error('Missing '+p[1]+' at '+p[0]);
    });
    if (ceeSceneAction==='setup') {
        parts.forEach(function(p) {
            var at=p[0];
            server.getCommands().performPrefixedCommand(server.createCommandSourceStack(),'setblock '+at.getX()+' '+at.getY()+' '+at.getZ()+' '+p[1]+p[2]);
            var st=level.getBlockState(at), b=st.getBlock();
            b.setPlacedBy(level,at,st,null,new (type('net.minecraft.world.item.ItemStack'))(b.asItem()));
            if (p[1]===battery) {
                var be=level.getBlockEntity(at), dev=data.deviceSD.getDevice(at);
                be.getBehaviour(type('com.simibubi.create.foundation.blockEntity.behaviour.scrollValue.ScrollValueBehaviour').TYPE).setValue(20000);
                dev.voltage=20; dev.acFrequency=20; dev.phaseOffset=60*(at.getX()-supply.getX());
                be.setChanged(); be.sendData();
            }
        });
    } else if (ceeSceneAction==='forward' || ceeSceneAction==='reverse') {
        phases.forEach(function(at,i) {
            if (block(at)!==battery) throw new Error('Missing phase source at '+at);
            var be=level.getBlockEntity(at), dev=data.deviceSD.getDevice(at);
            dev.phaseOffset=ceeSceneAction==='forward' ? 120*i : (360-120*i)%360;
            be.setChanged();
            be.sendData();
        });
    } else if (['connect','open','close','stop'].indexOf(ceeSceneAction)>=0) {
        phases.forEach(function(at) { if (block(at)!==battery) throw new Error('Missing phase source at '+at); });
        if (back && ceeSceneAction==='connect' && typeof ceeSceneFixture!=='undefined'
                && ceeSceneFixture==='simurail-bogey') {
            var trackState=level.getBlockState(back);
            if (block(back)!=='create:track') throw new Error('Missing feeder track at '+back);
            trackState.getBlock().ensureNodesExist(level,back,trackState);
        }
        var links = ceeSceneAction==='connect' ? wires : ceeSceneAction==='stop'
            ? wires.filter(function(w){return motor.equals(w[0].sourcePos()) || back && back.equals(w[0].sourcePos());})
            : [wires[0]];
        links.forEach(function(w) {
            if (!data.hasNode(w[0]) || !data.hasNode(w[1])) throw new Error('Unregistered terminal');
            var link=new Connection(w[0],w[1]);
            if (ceeSceneAction==='open' || ceeSceneAction==='stop') data.removeConnection(link);
            else if (!data.getConnections(w[0]).contains(link)) {
                if (back && back.equals(w[0].sourcePos())
                    && typeof ceeSceneFixture!=='undefined' && ceeSceneFixture==='simurail-bogey') {
                    // This lead crosses from track to a moving sublevel. The spool checks
                    // distance in world space and lets CEE set the conductor's length.
                    var distance=Math.sqrt(w[0].sableSourcePos(level).distSqr(w[1].sableSourcePos(level)));
                    if (!Number.isFinite(distance) || distance>standard.getMaxLength()) throw Error('Feeder outside wire spool reach');
                    data.connect(w[0],w[1],standard);
                } else data.connect(w[0],w[1],Wire.ofLength(standard,w[2]||8));
            }
        });
    } else if (ceeSceneAction!=='observe') throw new Error('Unknown motor action '+ceeSceneAction);
    var result={blocks:parts.map(function(p){return block(p[0]);}),tick:Number(level.getGameTime())};
    if (block(motor)===motorId) {
        var device=data.deviceSD.getDevice(motor), BranchIds=type('com.electromagnetism.integration.cee.BranchIds');
        result.shaftRpm=Number(level.getBlockEntity(motor).getSpeed());
        var fan=level.getBlockEntity(motor.offset(-3,3,-4));
        result.fanRpm=fan ? Number(fan.getSpeed()) : null;
        var torque=0, end=null;
        for (var axis=0;axis<3;axis++) for (var other=0;other<3;other++) if (axis!==other) {
            var t=data.ticker.electromagnetism$reading(BranchIds.branchId(device,'mutual/'+axis+'/'+other));
            if (!t.isPresent() || !t.get().torqueNewtonMetres().isPresent()) torque=NaN;
            else { torque+=Number(t.get().torqueNewtonMetres().getAsDouble()); end=t.get().windowEnd(); }
        }
        result.torqueNm=isFinite(torque) ? torque : null;
        result.windowEnd=end;
        result.phaseSupplyAmps=phases.map(function(at) {
            var source=data.deviceSD.getDevice(at);
            if (!source) return null;
            var r=data.ticker.electromagnetism$reading(BranchIds.branchId(source,'main'));
            return r.isPresent() ? Number(r.get().rmsCurrent()) : null;
        });
        result.phaseReadings=phases.map(function(at,i) {
            var r=data.ticker.electromagnetism$reading(BranchIds.branchId(device,'copper/'+i));
            return r.isPresent() ? [r.get().windowEnd(),r.get().rmsCurrent()] : null;
        });
    }
    if (contact && typeof ceeSceneFixture!=='undefined' && ceeSceneFixture==='simurail-coupler') {
        var front=level.getBlockEntity(contact), rear=level.getBlockEntity(back);
        if (!front || !rear) throw new Error('Missing coupler');
        result.coupled=back.equals(front.getCouplerPartner()) && contact.equals(rear.getCouplerPartner());
    }
    return JSON.stringify(result);
})();
