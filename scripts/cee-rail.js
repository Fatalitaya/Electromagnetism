(function () {
    function type(name) { return Java.loadClass(name); }

    // Origin is the central track block, one block below the first physics bogey.
    // Use setup at an empty loaded site, then connect on a later tick to assemble
    // the two cars. Use the returned storage positions in the motor-control scene.
    // After reopening the world, secure reinstalls the stand constraints. Pass the
    // saved front and rear coupler positions as -ContactOrigin and -ReturnOrigin.
    function trackScene() {
        var server=type('net.neoforged.neoforge.server.ServerLifecycleHooks').getCurrentServer();
        var level=server.overworld(), Pos=type('net.minecraft.core.BlockPos');
        var site=new Pos(ceeSceneOrigin[0],ceeSceneOrigin[1],ceeSceneOrigin[2]);
        var rail='create:track', bogey='simurail:physics_bogey', coupler='simurail:automatic_coupler';
        var blocks=[], cars=[];
        for (var x=-4;x<=7;x++) {
            blocks.push([site.offset(x,-1,0),'minecraft:stone',''],[site.offset(x,0,0),rail,'[shape=xo]']);
        }
        for (var index=0;index<2;index++) {
            var axle=site.offset(3*index,1,0),sign=index===0?1:-1;
            var deck=axle.above(), nose=deck.offset(sign,0,0);
            blocks.push([axle,bogey,'[facing=east]'],[deck,'minecraft:stone',''],
                [nose,coupler,'[facing='+(sign===1?'east':'west')+']']);
            var members=[axle,deck,nose];
            if (index===0) {
                // Attach every battery and gear to the chassis, including diagonal gear pairs.
                var support=function(x,y,z) {
                    var at=deck.offset(x,y,z);
                    members.push(at);
                    blocks.push([at,'minecraft:stone','']);
                };
                for (var x=0;x<=6;x++) support(x,1,1);
                support(0,0,1);
                for (var stage=0;stage<3;stage++) {
                    var z=-1-stage;
                    for (var x=-stage-1;x<=0;x++) support(x,0,z);
                    for (var h=1;h<=stage;h++) support(-stage,h,z);
                    for (var h=1;h<=stage+1;h++) support(-stage-1,h,z);
                }
                for (var h=0;h<4;h++) support(-3,h,-4);
            }
            cars.push(members);
        }
        function name(at) {return String(type('net.minecraft.core.registries.BuiltInRegistries').BLOCK.getKey(level.getBlockState(at).getBlock()));}
        function coords(at) {return [at.getX(),at.getY(),at.getZ()];}
        function secure(body,axle) {
            var center=body.getPlot().getCenterBlock();
            var helper=type('dev.ryanhcode.sable.api.command.SableCommandHelper');
            var container=helper.requireSubLevelContainer(server.createCommandSourceStack().withLevel(level));
            var pipeline=helper.requireSubLevelPhysicsSystem(container).getPipeline();
            var Vec=type('org.joml.Vector3d'), Quat=type('org.joml.Quaterniond');
            var fix=type('dev.ryanhcode.sable.api.physics.constraint.FixedConstraintConfiguration');
            pipeline.addConstraint(null,body,new fix(new Vec(axle.getX()+0.5,axle.getY()+0.5,axle.getZ()+0.5),
                new Vec(center.getX()+0.5,center.getY()+0.5,center.getZ()+0.5),new Quat()));
        }
        if (ceeSceneAction==='secure') {
            if (!ceeContactOrigin || !ceeReturnOrigin) throw new Error('Supply both saved coupler positions');
            var bodies=[ceeContactOrigin,ceeReturnOrigin].map(function(v) {
                var at=new Pos(v[0],v[1],v[2]);
                if (name(at)!==coupler) throw new Error('Missing coupler at '+at);
                var body=type('dev.ryanhcode.sable.Sable').HELPER.getContaining(level,at);
                if (!body || name(body.getPlot().getCenterBlock())!==bogey) throw new Error('Missing bogey body');
                return body;
            });
            bodies.forEach(function(body,i){secure(body,site.offset(3*i,1,0));});
            return JSON.stringify({site:coords(site),bodies:bodies.length});
        }
        blocks.forEach(function(b) {
            if (!level.isLoaded(b[0])) throw new Error('Unloaded assembly site '+b[0]);
            if (ceeSceneAction==='setup' && !level.isEmptyBlock(b[0])) throw new Error('Occupied assembly site '+b[0]);
            if (ceeSceneAction==='connect' && name(b[0])!==b[1]) throw new Error('Unexpected assembly part at '+b[0]);
        });
        if (ceeSceneAction==='observe') return JSON.stringify(blocks.map(function(b){return name(b[0]);}));
        if (ceeSceneAction==='setup') {
            blocks.forEach(function(b) {
                server.getCommands().performPrefixedCommand(server.createCommandSourceStack(),'setblock '+coords(b[0]).join(' ')+' '+b[1]+b[2]);
                if (b[1]===rail || b[1]===bogey || b[1]===coupler) {
                    var st=level.getBlockState(b[0]),block=st.getBlock();
                    block.setPlacedBy(level,b[0],st,null,new (type('net.minecraft.world.item.ItemStack'))(block.asItem()));
                }
            });
            return JSON.stringify({site:coords(site)});
        }
        if (ceeSceneAction!=='connect') throw new Error('Expected setup, connect or observe');
        var helper=type('dev.ryanhcode.sable.api.SubLevelAssemblyHelper'),bounds=type('dev.ryanhcode.sable.companion.math.BoundingBox3i');
        return JSON.stringify(cars.map(function(car) {
            var axle=car[0],nose=car[2],list=new (type('java.util.ArrayList'))();
            car.forEach(function(p){list.add(p);});
            function axis(method,reduce) {return Math[reduce].apply(null,car.map(function(p){return p[method]();}));}
            var box=new bounds(axis('getX','min'),axis('getY','min'),axis('getZ','min'),
                axis('getX','max'),axis('getY','max'),axis('getZ','max'));
            var body=helper.assembleBlocks(level,axle,list,box),center=body.getPlot().getCenterBlock();
            // Secure the car on the stationary load stand during contact and torque measurements.
            secure(body,axle);
            return {track:coords(site),motor:coords(center.above(2)),coupler:coords(center.offset(nose.subtract(axle))),bogey:coords(center)};
        }));
    }

    // Direct-fed control for the rail-contacts scene. Use one -Origin per motor.
    // Three 2:1 reductions drive an encased fan. Each phase lead and each neutral wire is 8 m.
    // To run four motors on one feeder, supply the same -SupplyOrigin (battery A)
    // to each connect. For independent circuits omit -SupplyOrigin.
    // For a coupled stand, use the front and rear coupler storage positions as
    // -ContactOrigin and -ReturnOrigin. For rail feed, first stop the existing wiring,
    // select -Fixture simurail-bogey, and use the front bogey and the rail block six
    // blocks east of the stand origin. Run connect on a later tick.
    // Forward sets A/B/C to 0/120/240 degrees. Reverse exchanges B and C.
    function motorControlScene() {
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
    }

    // Use a short, isolated circuit in a loaded overworld test area. -Origin is the CEE
    // creative resistor's storage BlockPos (on a moving Sable body use its plot coordinates).
    // Set the resistor to 120 ohms and the creative battery to 12 V DC. Connect load pin 1
    // to either battery pin, and load pin 0 to the contact under test. Connect the other
    // battery pin to the return. Leave these three wires in place throughout the scene.
    //
    // simurail-coupler: use pin 0 of each of two automatic couplers as contact and return.
    // Couple the vehicles normally, verify-connected, uncouple, verify-open, then reconnect.
    // simurail-bogey: use a stud on a physics bogey and a rail terminal on the same short
    // conductive track. Verify with both axles on, one axle on (verify-partial), both off
    // (verify-open), then rerail. Keep the battery circuit attached during movement.
    // simurail-studs: use two different studs on the same physics bogey instead. Check
    // the same three axle states to test whether the studs are bonded through the frame.
    // loconautics-bogey: wire a Create bogey on an assembled Loconautics car and a rail
    // terminal as above. Verify on track, after this bogey alone leaves the track
    // (verify-partial), after whole-car derailment (verify-open), and after rerailing.
    // For motor tests put -Origin at the motor, with a passive mechanical load and no
    // other shaft drive. DC: use a white CEE electric motor with nonzero speed setting.
    // Single-phase: use electromagnetism:ac_motor and a 12 V peak, 20 Hz battery.
    // For either motor, wire motor 0 through the selected contact pair to battery 0,
    // motor 1 directly to battery 1. Use -Drive dc or single-phase.
    // Three-phase: use electromagnetism:three_phase_motor and -Drive three-phase.
    // -SupplyOrigin selects battery A. Set three AC batteries to 12 V peak, 20 Hz,
    // A/B/C = 0/120/240 degrees. Wire A0 through the contact pair to motor 0,
    // B0/C0 directly to motor 1/2. Wire B1 and C1 separately to A1 (star neutral).
    // Opening the contact interrupts only phase A. To verify reverse rotation,
    // swap the B/C phase settings. Let motor and frequency readings settle first.
    // Run observe first and wait at least two server ticks after each physical change.
    function railContactsScene() {
        var action = ceeSceneAction, fixture = ceeSceneFixture;
        var coupler = fixture === 'simurail-coupler', loco = fixture === 'loconautics-bogey';
        var studs = fixture === 'simurail-studs';
        if (!coupler && !loco && !studs && fixture !== 'simurail-bogey') throw new Error('Select a rail contact fixture');
        if (['observe','verify-connected','verify-open','verify-partial'].indexOf(action) < 0 ||
                (coupler && action === 'verify-partial')) throw new Error('Unsupported rail contact action');
        if (typeof ceeSceneOrigin === 'undefined') throw new Error('Supply -Origin x,y,z at the load or motor');
        var level = Java.loadClass('net.neoforged.neoforge.server.ServerLifecycleHooks').getCurrentServer().overworld();
        var mod = loco ? 'loconautics' : 'simurail';
        var mods = Java.loadClass('net.neoforged.fml.ModList').get();
        if (!mods.isLoaded(mod)) throw new Error('Fixture needs ' + mod);
        var data = Java.loadClass('com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData').load(level);
        var Pos = Java.loadClass('net.minecraft.core.BlockPos');
        var Node = Java.loadClass('com.george_vi.electroenergetics.foundation.nodes.InWorldNode');
        var BranchIds = Java.loadClass('com.electromagnetism.integration.cee.BranchIds');
        function owner(pos, expected) {
            if (!level.isLoaded(pos)) throw new Error('Unloaded fixture at ' + pos);
            var d = data.deviceSD.getDevice(pos);
            if (!d || String(d.type.id()) !== expected) throw new Error('Expected ' + expected + ' at ' + pos);
            return d;
        }
        function peer(pos, pin) {
            var node = new Node(pin, pos), wires = data.getConnections(node);
            if (wires.size() !== 1) throw new Error('Expected one fixture wire at ' + node);
            var wire = wires.iterator().next();
            return wire.node1().equals(node) ? wire.node2() : wire.node1();
        }
        function degrees(s) { return ((s.phaseOffset % 360) + 360) % 360; }
        var drive = ceeDrive, three = drive === 'three-phase', ac = three || drive === 'single-phase';
        var at = new Pos(ceeSceneOrigin[0], ceeSceneOrigin[1], ceeSceneOrigin[2]);
        var blocks = Java.loadClass('net.minecraft.core.registries.BuiltInRegistries').BLOCK;
        var expectedBlock = {resistor:'electroenergetics:creative_resistor',dc:'electroenergetics:white_electric_motor',
            'single-phase':'electromagnetism:ac_motor','three-phase':'electromagnetism:three_phase_motor'}[drive];
        if (!level.isLoaded(at) || String(blocks.getKey(level.getBlockState(at).getBlock())) !== expectedBlock)
            throw new Error('Expected ' + expectedBlock + ' at ' + at);
        var load = data.deviceSD.getDevice(at), batteryType = 'electroenergetics:creative_battery';
        if (!load || (drive === 'resistor' && load.properties.resistance !== 120))
            throw new Error('Missing load device or incorrect resistor setting');
        var supplyPin = peer(at, 1), source, phases = [];
        if (three) {
            if (typeof ceeSupplyOrigin === 'undefined') throw new Error('Supply -SupplyOrigin at battery A');
            source = owner(new Pos(ceeSupplyOrigin[0], ceeSupplyOrigin[1], ceeSupplyOrigin[2]), batteryType);
            phases.push(source, owner(supplyPin.sourcePos(), batteryType), owner(peer(at, 2).sourcePos(), batteryType));
            if (supplyPin.id() !== 0 || peer(at, 2).id() !== 0 || data.getConnections(new Node(1,source.pos)).size() !== 2)
                throw new Error('Check the B/C phase leads and A star neutral');
            for (var i = 1; i < 3; i++) {
                var neutral = peer(phases[i].pos, 1);
                if (!neutral.equals(new Node(1,source.pos)) || !peer(phases[i].pos,0).equals(new Node(i,at)))
                    throw new Error('Incorrect three-phase star wiring');
            }
            if (degrees(source) !== 0 || [degrees(phases[1]),degrees(phases[2])].sort().join(',') !== '120,240')
                throw new Error('Expected three distinct phases spaced by 120 degrees');
        } else {
            source = owner(supplyPin.sourcePos(), batteryType);
            if (drive !== 'resistor' && supplyPin.id() !== 1) throw new Error('Connect motor pin 1 to battery pin 1');
            peer(source.pos, supplyPin.id());
            phases.push(source);
        }
        phases.forEach(function (s) {
            if (s.voltage !== 12 || s.acFrequency !== (ac ? 20 : 0)) throw new Error('Incorrect supply voltage or frequency');
        });
        var contactPin = peer(at, 0), returnPin = peer(source.pos, three ? 0 : 1 - supplyPin.id());
        var target = owner(contactPin.sourcePos(), loco ? 'electromagnetism:bogey_terminal' :
            coupler ? 'simurail:automatic_coupler' : 'simurail:physics_bogey');
        var back = owner(returnPin.sourcePos(), coupler ? 'simurail:automatic_coupler' :
            studs ? 'simurail:physics_bogey' : 'electromagnetism:rail_terminal');
        if (studs !== target.pos.equals(back.pos) || contactPin.equals(returnPin))
            throw new Error('Check the fixture contact and return positions and pins');
        peer(target.pos, contactPin.id());
        peer(back.pos, returnPin.id());
        var entity = level.getBlockEntity(target.pos), physical;
        if (coupler) {
            var other = level.getBlockEntity(back.pos);
            if (!entity.hasCouplerPartner() && !other.hasCouplerPartner()) physical = 'open';
            else if (back.pos.equals(entity.getCouplerPartner()) && target.pos.equals(other.getCouplerPartner())
                    && entity.isPrimary() !== other.isPrimary()) physical = 'connected';
            else throw new Error('Couplers are paired elsewhere or still settling');
        } else if (!loco) {
            var axles = Number(entity.getAxle(true).hasTrack()) + Number(entity.getAxle(false).hasTrack());
            physical = ['open','partial','connected'][axles];
        } else {
            var registry = Java.loadClass('com.lycoris.loconautics.trainphysics.state.SableTrainRegistry');
            var bodies = Java.loadClass('dev.ryanhcode.sable.api.sublevel.SubLevelContainer').getContainer(level);
            registry.all().forEach(function (train) {
                var car = train.car();
                if (String(train.level().dimension().location()) !== String(level.dimension().location()) || !car || !bodies) return;
                var body = bodies.getSubLevel(car.subLevelId());
                if (!body) return;
                car.bogeys().forEach(function (bogey) {
                    if (!body.getPlot().getCenterBlock().offset(bogey.localPos()).equals(target.pos)) return;
                    if (physical) throw new Error('Ambiguous Loconautics bogey owner');
                    physical = train.isDerailed() ? 'open' : train.isBogeyOffTrack(bogey.localPos()) ? 'partial' : 'connected';
                });
            });
            if (!physical) throw new Error('Target bogey must belong to a loaded Loconautics car');
        }
        function reading(device, role) {
            var value = data.ticker.electromagnetism$reading(BranchIds.branchId(device, role));
            return value.isPresent() ? value.get() : null;
        }
        var r = reading(load, ac ? 'copper/0' : 'main'), tick = Number(level.getGameTime());
        function sameWindow(sample) {
            return !!(r && sample && sample.windowStart() === r.windowStart() && sample.windowEnd() === r.windowEnd());
        }
        var fresh = !!(r && r.windowEnd() > r.windowStart() && Math.abs(r.windowEnd() - tick * 0.05) <= 0.051);
        var sourceAngles = [];
        var supplies = phases.map(function (s) {
            var phase = Java.loadClass('java.lang.Math').toRadians(s.phaseOffset) + Math.PI / 2;
            var role = ac ? 'source/ac/' + Java.loadClass('java.lang.Double').toHexString(phase) : 'source/dc';
            var v = reading(s,role);
            fresh = fresh && sameWindow(v) && Math.abs(v.rmsVoltage() - (ac ? 12 / Math.sqrt(2) : 12)) < 0.2;
            if (three && v && v.phase().isPresent()) sourceAngles.push(v.phase().getAsDouble());
            return v ? v.rmsVoltage() : null;
        });
        var amps = r ? r.rmsCurrent() : null;
        var conducting = physical === 'connected' || (physical === 'partial' && !loco);
        var report = {fixture:fixture, drive:drive, supplyRmsVolts:supplies, action:action, modVersion:String(mods.getModContainerById(mod).get().getModInfo().getVersion()),
            tick:tick, contact:String(target.pos), returnPosition:String(back.pos), physical:physical, fresh:fresh,
            loadRmsAmps:amps, windowEndSeconds:r ? r.windowEnd() : null};
        var electrical = conducting ? amps > 0.09 && amps < 0.101 : amps < 1e-6;
        if (drive !== 'resistor') {
            var motor = level.getBlockEntity(at);
            report.generatedRpm = motor.getGeneratedSpeed();
            report.shaftRpm = motor.getSpeed();
            // Motor 0 is the switched line. The single-phase start capacitor also
            // draws current, so read the supply lead rather than its main winding.
            var line = reading(source,'main');
            fresh = fresh && sameWindow(line);
            report.lineRmsAmps = line ? line.rmsCurrent() : null;
            electrical = conducting ? report.lineRmsAmps > 1e-4 && Math.abs(report.generatedRpm) > 0
                && Math.sign(report.generatedRpm) === Math.sign(report.shaftRpm) : report.lineRmsAmps < 1e-5;
            if (conducting) {
                var axes = three ? 3 : 2, torque = 0;
                if (ac) {
                    for (var axis = 0; axis < axes; axis++) {
                        for (var field = 0; field < axes; field++) {
                            if (axis === field) continue;
                            var mutual = reading(load,'mutual/' + axis + '/' + field);
                            if (!sameWindow(mutual) || !mutual.torqueNewtonMetres().isPresent()) fresh = false;
                            else torque += mutual.torqueNewtonMetres().getAsDouble();
                        }
                    }
                } else if (r && r.torqueNewtonMetres().isPresent()) torque = r.torqueNewtonMetres().getAsDouble();
                else fresh = false;
                report.motorTorqueNm = torque;
                electrical = electrical && torque * report.shaftRpm > 0;
            }
            if (three && conducting) {
                electrical = electrical && sourceAngles.length === 3;
                for (var sourceLeg = 0; sourceLeg < sourceAngles.length; sourceLeg++) {
                    var sourceDelta = sourceAngles[sourceLeg] - sourceAngles[(sourceLeg + 1) % 3];
                    electrical = electrical && Math.abs(Math.cos(sourceDelta) + 0.5) < 0.05;
                }
                var angles = [], currents = [];
                for (var pin = 0; pin < 3; pin++) {
                    var v = reading(load,'supply/' + pin), winding = reading(load,'copper/' + pin);
                    if (!sameWindow(v) || !sameWindow(winding) || !v.phase().isPresent() || !v.frequency().isPresent()
                        || Math.abs(v.frequency().getAsDouble() - 20) > 1) { electrical = false; break; }
                    angles.push(v.phase().getAsDouble());
                    currents.push(winding.rmsCurrent());
                }
                report.phaseRmsAmps = currents;
                report.motorPhaseRadians = angles;
                for (var leg = 0; leg < angles.length; leg++) {
                    var delta = angles[leg] - angles[(leg + 1) % 3];
                    // The wheel/contact resistance is in phase A only. The floating motor
                    // neutral shifts under load even when the three sources are 120° apart.
                    electrical = electrical && currents[leg] > 1e-4
                        && Math.sin(delta) * report.shaftRpm > 0;
                }
            } else if (conducting && ac) {
                var supply = reading(load,'supply/0'), auxiliary = reading(load,'copper/1');
                electrical = electrical && sameWindow(supply) && supply.frequency().isPresent()
                    && Math.abs(supply.frequency().getAsDouble() - 20) < 1 && sameWindow(auxiliary) && auxiliary.rmsCurrent() > 1e-4;
            } else if (!conducting && !three) {
                electrical = electrical && Math.abs(report.generatedRpm) < 0.01;
            }
            report.fresh = fresh;
        }
        if (action !== 'observe') {
            if ('verify-' + physical !== action || !fresh || !electrical)
                throw new Error('Rail contact verification failed: ' + JSON.stringify(report));
            report.passed = true;
        }
        return JSON.stringify(report);
    }

    // Server-side sample used by the train benchmark. The driver moves the train
    // using Create controls or a schedule; sampling never changes its speed or fuel.
    function trainScene() {
        if (typeof ceeTrainId === 'undefined') throw new Error('Select the assembled Create train with -TrainId');
        var UUID = Java.loadClass('java.util.UUID'), train = Java.loadClass('com.simibubi.create.Create').RAILWAYS.trains.get(UUID.fromString(ceeTrainId));
        if (!train || train.invalid || train.derailed) throw new Error('Expected a valid assembled train on track');
        var level = Java.loadClass('net.neoforged.neoforge.server.ServerLifecycleHooks').getCurrentServer().overworld();
        var Circuit = Java.loadClass('com.electromagnetism.integration.cee.moving.MovingCircuit');
        var present = false, motors = 0, fresh = true, amps = 0, torque = 0, rpm = 0;
        var tick = Number(level.getGameTime());
        train.carriages.forEach(function (car) {
            var dimension = car.getDimensionalIfPresent(level.dimension());
            if (dimension == null) return;
            present = true;
            var entity = dimension.entity == null ? null : dimension.entity.get();
            if (!entity || !entity.getContraption()) { fresh = false; return; }
            Circuit.of(entity.getContraption()).motors().forEach(function (motor) {
                motors++;
                fresh = fresh && Math.abs(motor.endSeconds() - tick * 0.05) <= 0.051
                    && isFinite(motor.rmsAmps()) && isFinite(motor.torqueNewtonMetres());
                amps = Math.max(amps, motor.rmsAmps());
                torque += motor.torqueNewtonMetres();
                rpm = Math.max(rpm, Math.abs(motor.rpm()));
            });
        });
        if (!present) throw new Error('Train must be in the overworld');
        fresh = fresh && motors > 0;
        var config = Java.loadClass('com.simibubi.create.infrastructure.config.AllConfigs').server().trains;
        var fuel = Number(train.fuelTicks);
        return JSON.stringify({train:String(train.id), tick:tick, electricMotor:motors > 0, fuelTicks:fuel,
            speed:Number(train.speed), targetSpeed:Number(train.targetSpeed), acceleration:train.acceleration(),
            createAcceleration:(fuel > 0 ? config.poweredTrainAcceleration : config.trainAcceleration).getF() / 400,
            fresh:fresh, amps:fresh ? amps : null, torque:fresh ? torque : null, rpm:fresh ? rpm : null});
    }

    switch (ceeScene) {
        case 'track': return trackScene();
        case 'motor-control': return motorControlScene();
        case 'rail-contacts': return railContactsScene();
        case 'train': return trainScene();
        default: throw new Error('Unknown scene: ' + ceeScene);
    }
})();
