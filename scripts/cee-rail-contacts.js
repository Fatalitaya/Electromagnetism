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
(function () {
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
    var World = Java.loadClass('com.electromagnetism.integration.cee.nativebridge.CeeNativeWorld');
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
        var value = data.ticker.electromagnetism$reading(World.branchId(device, role));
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
})();
