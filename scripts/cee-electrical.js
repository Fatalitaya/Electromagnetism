(function () {
    // Run setup on the server and connect on a later tick. The loads fixture includes the wiper,
    // energy meter and thermal loads.
    function devicesScene() {
        var sceneAction=typeof ceeSceneAction==='undefined'?'observe':ceeSceneAction;
        var sceneFixture=typeof ceeSceneFixture==='undefined'?'components':ceeSceneFixture;
        var semiconductors=sceneFixture==='semiconductors';
        if(!semiconductors&&sceneFixture!=='components'&&sceneFixture!=='loads')throw new Error('Unknown fixture '+sceneFixture);
        var loadFixture=sceneFixture==='loads';
        var sceneActions=['setup','connect','observe'].concat(loadFixture
            ?['start','stop','wiper-low','wiper-high','meter-reset']:['open','close','discharge','charge']);
        if(semiconductors)sceneActions=['setup','connect','observe','start','stop'];
        if(sceneActions.indexOf(sceneAction)<0)throw new Error('Unsupported '+sceneFixture+' action: '+sceneAction);
        var SceneBranchIds=Java.loadClass('com.electromagnetism.integration.cee.BranchIds');
        var SceneTag=Java.loadClass('net.minecraft.nbt.CompoundTag');
        var sceneRows=loadFixture?[
            {name:'redstone_divider',z:66,kind:'redstone_potentiometer',volts:12,
             expected:'Pin 1 is the wiper. With the source on, wiper-low gives about 12 V to return, wiper-high about 0 V.'},
            {name:'energy_meter',z:74,kind:'energy_meter',volts:12,
             expected:'About 1.2 W through a 120-ohm load. Energy increases while running and holds after stop; meter-reset starts a new counter.'},
            {name:'bulb',z:82,kind:'bulb',volts:120,
             expected:'With power on, the bulb warms and its light output increases; after stop it cools and dims.'},
            {name:'buzzer',z:90,kind:'buzzer',volts:12,
             expected:'Delivered buzzer voltage follows the accepted RMS voltage when powered and drops to zero after stop.'},
            {name:'heater',z:98,kind:'resistive_heater',volts:120,
             expected:'Positive power and rising temperature when powered; power drops promptly after stop and temperature decays.'}
        ]:[
            {name:'diode_forward',z:10,kind:'diode',input:1,output:0},
            {name:'diode_reverse',z:18,kind:'diode',input:0,output:1},
            {name:'capacitor',z:26,kind:'capacitor',input:0,output:1},
            {name:'inductor',z:34,kind:'inductor',input:0,output:1},
            {name:'relay',z:42,kind:'relay',input:2,output:3},
            {name:'double_switch',z:50,kind:'double_switch',input:0,output:2},
            {name:'fuse',z:58,kind:'fuse',input:0,output:1}
        ];
        if(semiconductors)sceneRows=[
            {name:'detector',z:106,kind:'electromagnetism:detector_diode',input:1,output:0},
            {name:'six_pulse',z:114,kind:'electromagnetism:three_phase_rectifier',input:0,output:3}
        ];
        var sceneItems=[];
        sceneRows.forEach(function(row){
            var items=[{x:48,kind:'creative_battery',role:'source'}, {x:56,kind:row.kind,role:'dut'}];
            if(!loadFixture||row.name==='energy_meter')items.push({x:60,kind:'creative_resistor',role:'load'});
            if(!loadFixture)items.push({x:64,kind:'ammeter',role:'ammeter'});
            if(!loadFixture||row.name==='redstone_divider')items.push({x:68,kind:'voltmeter',role:'voltmeter'});
            if(row.name==='six_pulse'){
                items.push({x:50,kind:'creative_battery',role:'phase_b'},{x:52,kind:'creative_battery',role:'phase_c'});
            }
            items.forEach(function(item){item.z=row.z;item.row=row.name;sceneItems.push(item);});
            if(row.name==='relay')sceneItems.push({x:52,z:row.z,row:row.name,kind:'creative_battery',role:'coil_source'});
        });
        function scenePosition(x,z){return new Pos(x,-59,z);}
        function sceneDevice(x,z){return data.deviceSD.getDevice(scenePosition(x,z));}
        function sceneId(kind){return Id.parse(kind.indexOf(':')<0?'electroenergetics:'+kind:kind);}
        function sceneBlock(kind){return Registry.BLOCK.get(sceneId(kind));}
        function sceneVoltage(x,z,volts){
            var at=scenePosition(x,z),be=level.getBlockEntity(at),device=sceneDevice(x,z);
            be.getBehaviour(Scroll.TYPE).setValue(volts*1000);
            device.voltage=volts;device.acFrequency=0;device.phaseOffset=0;
            be.setChanged();be.sendData();
        }
        var sceneLinks=[];
        var sceneWires=[];
        function sceneLink(row,x,pin,otherX,otherPin){
            var a=scenePosition(x,row.z),b=scenePosition(otherX,row.z);
            sceneWires.push({row:row.name,a:[x,pin],b:[otherX,otherPin],from:new Node(pin,a),
                to:new Node(otherPin,b),length:Math.sqrt(a.distSqr(b))+1});
        }
        sceneRows.forEach(function(row){
            if(loadFixture){
                sceneLink(row,48,0,56,0);
                if(row.name==='redstone_divider'){
                    sceneLink(row,48,1,56,2);sceneLink(row,56,1,68,0);sceneLink(row,56,2,68,1);
                }else{
                    sceneLink(row,48,1,56,1);
                    if(row.name==='energy_meter'){
                        sceneLink(row,56,2,60,0);sceneLink(row,56,3,60,1);
                    }
                }
                return;
            }
            sceneLink(row,48,0,56,row.input);sceneLink(row,56,row.output,60,0);
            sceneLink(row,60,1,64,0);
            if(row.name==='six_pulse'){
                sceneLink(row,50,0,56,1);sceneLink(row,52,0,56,2);
                sceneLink(row,48,1,50,1);sceneLink(row,50,1,52,1);
                sceneLink(row,64,1,56,4);
            }else if(row.name==='double_switch'){
                sceneLink(row,64,1,56,3);sceneLink(row,56,1,48,1);
            }else sceneLink(row,64,1,48,1);
            sceneLink(row,60,0,68,0);sceneLink(row,60,1,68,1);
            if(row.name==='relay'){sceneLink(row,52,0,56,0);sceneLink(row,52,1,56,1);}
        });
        // A missing block type or unloaded chunk would leave the scene partly built.
        sceneItems.forEach(function(item){
            if(!Registry.BLOCK.containsKey(sceneId(item.kind)))throw new Error('Missing registry entry '+item.kind);
            if(!level.isLoaded(scenePosition(item.x,item.z)))throw new Error('Scene chunk is not loaded: '+item.x+','+item.z);
        });
        if(sceneAction==='setup'){
            var firstZ=semiconductors?104:loadFixture?64:8,lastZ=semiconductors?116:loadFixture?100:60;
            for(var sx=46;sx<=70;sx++)for(var sz=firstZ;sz<=lastZ;sz++)for(var sy=-60;sy<=-58;sy++){
                var check=new Pos(sx,sy,sz);
                if(!level.isLoaded(check))throw new Error('Unloaded scene volume: '+check);
                if(!level.isEmptyBlock(check))throw new Error('Occupied scene volume: '+check+'; use observe');
            }
            var floor=Registry.BLOCK.get(Id.parse('minecraft:smooth_stone')).defaultBlockState();
            for(var sx=46;sx<=70;sx++)for(var sz=firstZ;sz<=lastZ;sz++)level.setBlockAndUpdate(new Pos(sx,-60,sz),floor);
            sceneItems.forEach(function(item){
                var at=scenePosition(item.x,item.z),block=sceneBlock(item.kind),state=block.defaultBlockState();
                level.setBlockAndUpdate(at.south(),floor);level.setBlockAndUpdate(at,state);
                // The energy meter needs a placer because CEE records its owner during placement.
                var placer=item.kind==='energy_meter'
                    ?Java.loadClass('net.neoforged.neoforge.common.util.FakePlayerFactory').getMinecraft(level):null;
                block.setPlacedBy(level,at,state,placer,new Stack(block.asItem()));
                if(!sceneDevice(item.x,item.z))throw new Error('Device registration failed: '+at);
                if(item.kind==='creative_battery')sceneVoltage(item.x,item.z,loadFixture||semiconductors?0:12);
                if(item.role==='load'){
                    var be=level.getBlockEntity(at);be.setResistance(120);be.setChanged();be.sendData();
                }
                if(item.kind==='redstone_potentiometer'){
                    var be=level.getBlockEntity(at);
                    be.getBehaviour(Scroll.TYPE).setValue(1000000); // Resistance is supplied in milliohms.
                    sceneDevice(item.x,item.z).resistance=1000;
                    be.setChanged();be.sendData();
                }
            });
        }else{
            // A mismatched fixture could apply the requested voltage to a different circuit.
            sceneItems.forEach(function(item){
                var at=scenePosition(item.x,item.z);
                if(!level.getBlockState(at).is(sceneBlock(item.kind))||!sceneDevice(item.x,item.z))throw new Error('Fixture mismatch: '+at);
            });
            if(sceneAction==='connect'){
                sceneWires.forEach(function(wire){
                    [wire.from,wire.to].forEach(function(node){
                        if(!data.hasNode(node))throw new Error('Terminal not registered; wait a game tick: '+node);
                        if(!data.getConnections(node).isEmpty())throw new Error('Fixture already or partially connected: '+node);
                    });
                });
                sceneWires.forEach(function(link){
                    var wire=Wire.ofLength(Types.STANDARD.get(),link.length);
                    data.connect(link.from,link.to,wire);
                    sceneLinks.push({row:link.row,a:link.a,b:link.b,ohms:wire.getResistance()});
                });
            }else if(sceneAction==='open'||sceneAction==='close'){
                var closed=sceneAction==='close';
                var at=scenePosition(56,50);
                var property=Java.loadClass('com.george_vi.electroenergetics.content.cut_off_switch.CutOffSwitchBlock').CLOSED;
                level.setBlockAndUpdate(at,level.getBlockState(at).setValue(property,Java.loadClass('java.lang.Boolean').valueOf(closed)));
                sceneDevice(56,50).isClosed=closed;
                sceneVoltage(52,42,closed?12:0);
            }else if(sceneAction==='discharge'||sceneAction==='charge'){
                sceneVoltage(48,26,sceneAction==='charge'?12:0);
            }else if(semiconductors&&(sceneAction==='start'||sceneAction==='stop')){
                var on=sceneAction==='start';
                if(on&&sceneWires.some(function(w){return !data.isConnected(w.from,w.to);}))
                    throw new Error('Connect the semiconductor fixture before starting');
                sceneVoltage(48,106,on?1:0);
                [48,50,52].forEach(function(x){
                    sceneVoltage(x,114,on?12:0);
                    var source=sceneDevice(x,114);
                    source.acFrequency=on?50:0;source.phaseOffset=(x-48)*60;
                });
            }else if(sceneAction==='start'||sceneAction==='stop'){
                if(sceneAction==='start'&&sceneWires.some(function(wire){return !data.isConnected(wire.from,wire.to);}))
                    throw new Error('Connect all fixture wires before starting');
                sceneRows.forEach(function(row){sceneVoltage(48,row.z,sceneAction==='start'?row.volts:0);});
            }else if(sceneAction==='wiper-low'||sceneAction==='wiper-high'){
                var at=scenePosition(55,sceneRows[0].z),power=Registry.BLOCK.get(Id.parse('minecraft:redstone_block'));
                if(!level.isEmptyBlock(at)&&!level.getBlockState(at).is(power))throw new Error('Unexpected wiper control block: '+at);
                var air=Registry.BLOCK.get(Id.parse('minecraft:air'));
                level.setBlockAndUpdate(at,(sceneAction==='wiper-high'?power:air).defaultBlockState());
            }else if(sceneAction==='meter-reset'){
                sceneDevice(56,sceneRows[1].z).electromagnetism$resetCounter();
            }
        }
        if(sceneAction!=='observe'){data.deviceSD.setDirty();data.setDirty();}
        function sceneReading(id){
            var optional=data.ticker.electromagnetism$reading(id);
            if(!optional.isPresent())return null;
            var r=optional.get(),temperature=r.temperatureKelvin();
            return {volts:r.meanVoltage(),amps:r.meanCurrent(),watts:r.activePower(),
                rmsVolts:r.rmsVoltage(),rmsAmps:r.rmsCurrent(),
                absorbedJoules:r.totalAbsorbedEnergy(),returnedJoules:r.totalReturnedEnergy(),
                temperatureKelvin:temperature.isPresent()?temperature.getAsDouble():null,
                windowStart:r.windowStart(),windowEnd:r.windowEnd()};
        }
        var sceneProgress=data.ticker.electromagnetism$nativeProgress();
        return JSON.stringify({action:sceneAction,fixture:sceneFixture,dimension:'minecraft:overworld',deviceY:-59,gameTime:level.getGameTime(),
            status:String(data.ticker.electromagnetism$nativeStatus()),
            progress:String(sceneProgress),blockers:String(data.ticker.electromagnetism$inspectInputs().blockers()),
            linksCreated:sceneLinks,expectedLinks:sceneWires.length,
            wiring:sceneWires.map(function(wire){
                return {row:wire.row,a:wire.a,b:wire.b,connected:data.isConnected(wire.from,wire.to)};
            }),
            scenarios:loadFixture?sceneRows:null,
            note:sceneAction==='observe'?'Accepted readings':'Readings may precede this mutation; run observe on a subsequent game tick',
            devices:sceneItems.map(function(item){
                var device=sceneDevice(item.x,item.z),role=item.role==='source'||item.role==='coil_source'?'source/dc':'main';
                if(item.kind==='diode')role='junction';
                if(item.kind==='electromagnetism:three_phase_rectifier')role='upper/0';
                if(item.kind==='creative_battery'&&device.acFrequency!==0)
                    role='source/ac/'+Java.loadClass('java.lang.Double').toHexString(Java.loadClass('java.lang.Math').toRadians(device.phaseOffset)+Math.PI/2);
                var id=item.kind==='energy_meter'?SceneBranchIds.meterBranchId(device,0):SceneBranchIds.branchId(device,role);
                var tag=new SceneTag();device.write(tag);
                var at=scenePosition(item.x,item.z),be=level.getBlockEntity(at),details=null;
                if(item.kind==='electromagnetism:three_phase_rectifier'){
                    details=['upper/0','upper/1','upper/2','lower/0','lower/1','lower/2'].map(function(leg){
                        return sceneReading(SceneBranchIds.branchId(device,leg));
                    });
                }else if(item.kind==='energy_meter'){
                    details={closed:device.isClosed,counterId:String(device.electromagnetism$counterIdentity()),
                        displayedWatts:be.activePower,displayedKwh:be.totalEnergy};
                }else if(item.kind==='redstone_potentiometer'){
                    details={trackOhms:device.resistance,wiperPosition:device.progress,redstone:level.getBestNeighborSignal(at),
                        secondTrack:sceneReading(SceneBranchIds.branchId(device,'track/1'))};
                }else if(item.kind==='bulb'||item.kind==='buzzer'){
                    var saved=be.saveWithoutMetadata(level.registryAccess());
                    details=item.kind==='bulb'?{lightFraction:saved.getFloat('Light')}:{deliveredVolts:saved.getDouble('Voltage')};
                }else if(item.kind==='resistive_heater'){
                    details={heatFraction:be.heat,deliveredVolts:be.voltage};
                }
                return {row:item.row,role:item.role,kind:item.kind,x:item.x,z:item.z,settings:String(tag),
                    state:String(level.getBlockState(at)),details:details,reading:sceneReading(id)};
            })});
    }

    // Run setup on the server, connect on a later tick, then observe. Machine and instrument fixtures
    // occupy separate sites.
    function machinesScene() {
        var machineAction = typeof ceeSceneAction === 'undefined' ? 'observe' : ceeSceneAction;
        var circuitBench = typeof ceeSceneFixture !== 'undefined' && ceeSceneFixture === 'bench';
        var machineActions = ['setup', 'connect', 'observe', 'start', 'start-three-phase', 'stop', 'input-low', 'input-high', 'input-normal', 'load-light', 'load-heavy', 'load-normal', 'transformer-unity', 'transformer-rated', 'verify-machines'];
        if (circuitBench) machineActions = ['setup','connect','observe','start','stop','signal-high','signal-low','wiper-high','wiper-low','core-down','core-up','core-unity'];
        if (machineActions.indexOf(machineAction) < 0) throw new Error('Unsupported machine action: ' + machineAction);
        var MachineBranchIds = Java.loadClass('com.electromagnetism.integration.cee.BranchIds');
        var machineRows = circuitBench ? [
            {name:'series_rc', z:66, expected:'20 Hz AC through capacitor and 120 ohms. Steady load RMS current is nonzero, mean is near zero.'},
            {name:'series_rl', z:70, expected:'20 Hz AC through inductor and 120 ohms. Compare winding and load RMS currents.'},
            {name:'half_wave', z:74, expected:'Positive half cycles pass from anode 1 to cathode 0. Load mean voltage is positive and below RMS.'},
            {name:'shaft_divider', z:78, expected:'12 V across pins 0/2. Wiper pin 1 approaches 12 V at progress 0 and 0 V at progress 1.'},
            {name:'core_pair', z:82, expected:'Adjacent east/west cores. Under 120 ohms expect secondary/primary RMS near 1 by default, 0.5 with core-down, 2 with core-up.'},
            {name:'relay_indicators', z:86, expected:'Low enables the second lamp, high the first. Stop extinguishes both.'}
        ] : [
            {name: 'transformer_down', z: 10, expected: '20 Hz AC; Np/Ns=2; secondary RMS approximately half primary, with winding/wire losses.'},
            {name: 'transformer_up', z: 18, expected: '20 Hz AC; Np/Ns=0.5; secondary RMS approximately twice primary, with winding/wire losses.'},
            {name: 'regulator', z: 26, expected: '12 V DC target; 11/12/14 V input should regulate near 12 V after settling; tap range 0.8..1.2.'},
            {name: 'generator_single_phase', z: 34, expected: 'Single-phase sine AC, permanent stator, 32 rpm drive; frequency 6.4 Hz at 12 pole pairs; voltage changes polarity and decays after stop.'},
            {name: 'generator_three_phase', z: 42, expected: 'Three equal phase-neutral loads; frequency meter approximately 6.4 Hz at 12 pole pairs. Synchroscope compares the same ABC bus on both sides: valid order and approximately zero degrees. This is a same-bus reference check, not independent-generator synchronization.'},
            {name: 'motor', z: 50, expected: '12 V DC through 120 ohm ballast; finite winding current and shaft response; current decays after stop.'},
            {name: 'bridge_rectifier', z: 58, expected: '20 Hz, 12 V peak AC; full-wave pulsating positive load voltage, with two diode drops; no smoothing capacitor.'}
        ];
        var machineItems = [], machineWires = [];
        function machinePos(item) { return new Pos(item.x, item.y, item.z); }
        function machineDevice(item) { return data.deviceSD.getDevice(machinePos(item)); }
        function machineEntity(item) { return level.getBlockEntity(machinePos(item)); }
        function machineItem(row, role, x, dz, kind, properties, electrical) {
            var item = {row: row.name, role: role, x: x, y: -59, z: row.z + dz,
                kind: kind.indexOf(':') < 0 ? 'electroenergetics:' + kind : kind,
                properties: properties || {}, electrical: electrical !== false};
            machineItems.push(item);
            return item;
        }
        function machineLink(a, pinA, b, pinB) { machineWires.push({a: a, pinA: pinA, b: b, pinB: pinB}); }
        machineRows.forEach(function(row) {
            var source, dut, load;
            if (circuitBench) {
                var alternating = ['series_rc','series_rl','half_wave','core_pair'].indexOf(row.name) >= 0;
                source = row.source = machineItem(row,'source',80,0,'creative_battery',{ac:String(alternating)});
                source.ac = alternating;
                if (row.name === 'shaft_divider') {
                    dut = machineItem(row,'divider',88,0,'potentiometer');
                    row.drive = machineItem(row,'drive',88,0,'create:creative_motor',{facing:'down'},false);
                    row.drive.y = -58;
                    var meter = machineItem(row,'meter',96,0,'voltmeter');
                    machineLink(source,0,dut,0); machineLink(source,1,dut,2);
                    machineLink(dut,1,meter,0); machineLink(dut,2,meter,1);
                } else if (row.name === 'relay_indicators') {
                    var normal = machineItem(row,'normal',87,0,'redstone_relay',{inverted:'false'});
                    var inverted = machineItem(row,'inverted',89,0,'redstone_relay',{inverted:'true'});
                    var lamps = machineItem(row,'lamps',94,0,'indicator_bulb',{side:'2'});
                    machineLink(source,0,normal,0); machineLink(normal,1,lamps,0); machineLink(lamps,1,source,1);
                    machineLink(source,0,inverted,0); machineLink(inverted,1,lamps,2); machineLink(lamps,3,source,1);
                } else {
                    load = machineItem(row,'load',96,0,'creative_resistor');
                    if (row.name === 'core_pair') {
                        var primary = machineItem(row,'primary',88,0,'transformer_core',{facing:'east'});
                        var secondary = machineItem(row,'secondary',89,0,'transformer_core',{facing:'west'});
                        machineLink(source,0,primary,0); machineLink(source,1,primary,1);
                        machineLink(secondary,0,load,0); machineLink(load,1,secondary,1);
                    } else {
                        var kind = {series_rc:'capacitor',series_rl:'inductor',half_wave:'diode'}[row.name];
                        dut = machineItem(row,'dut',88,0,kind);
                        machineLink(source,0,dut,kind === 'diode' ? 1 : 0);
                        machineLink(dut,kind === 'diode' ? 0 : 1,load,0); machineLink(load,1,source,1);
                    }
                }
                return;
            }
            if (row.name.indexOf('generator_') === 0) {
                row.drive = machineItem(row, 'drive', 87, 0, 'create:creative_motor', {facing: 'east'}, false);
                row.rotor = machineItem(row, 'rotor', 88, 0, 'alternator_rotor', {axis: 'x'}, false);
                row.stator = machineItem(row, 'stator', 88, 1, 'stator', {facing: 'north'}, false);
                row.brush = machineItem(row, 'brush', 89, 0,
                    row.name === 'generator_single_phase' ? 'alternator_brushes' : 'three_phase_alternator_brushes', {facing: 'east'});
                for (var phase = 1; phase <= (row.name === 'generator_single_phase' ? 1 : 3); phase++) {
                    load = machineItem(row, 'load_' + phase, 96, (phase - 1) * 2, 'creative_resistor');
                    machineLink(row.brush, phase, load, 0);
                    machineLink(load, 1, row.brush, 0); // Terminal 0 is neutral. Terminals 1 through 3 carry the phases.
                }
                if (row.name === 'generator_three_phase') {
                    row.frequency = machineItem(row, 'frequency', 92, 2, 'frequency_meter', {facing: 'north', waterlogged: 'false'});
                    row.synchroscope = machineItem(row, 'synchroscope', 92, 4, 'synchroscope', {facing: 'north', waterlogged: 'false'});
                    machineLink(row.brush, 1, row.frequency, 0);
                    machineLink(row.brush, 0, row.frequency, 1);
                    for (var phase = 0; phase < 3; phase++) {
                        machineLink(row.brush, phase + 1, row.synchroscope, phase);
                        machineLink(row.brush, phase + 1, row.synchroscope, phase + 3);
                    }
                }
                return;
            }
            var ac = row.name.indexOf('transformer_') === 0 || row.name === 'bridge_rectifier';
            source = row.source = machineItem(row, 'source', 80, 0, 'creative_battery', {ac: String(ac)});
            source.ac = ac;
            load = row.load = machineItem(row, row.name === 'motor' ? 'ballast' : 'load', 96, 0, 'creative_resistor');
            if (row.name.indexOf('transformer_') === 0) {
                dut = row.dut = machineItem(row, 'dut', 88, 0, 'transformer');
                machineLink(source, 0, dut, 0); machineLink(source, 1, dut, 1);
                machineLink(dut, 2, load, 0); machineLink(load, 1, dut, 3);
            } else if (row.name === 'regulator') {
                dut = row.dut = machineItem(row, 'dut', 88, 0, 'voltage_regulator', {top: 'true', bottom: 'true', sliced: 'false'});
                machineLink(source, 0, dut, 0); machineLink(source, 1, dut, 3);
                machineLink(dut, 1, load, 0); machineLink(load, 1, dut, 2);
            } else if (row.name === 'motor') {
                dut = row.dut = machineItem(row, 'dut', 88, 0, 'white_electric_motor');
                machineLink(source, 0, load, 0); machineLink(load, 1, dut, 0); machineLink(dut, 1, source, 1);
            } else {
                // The CEE diode conducts from anode 1 to cathode 0.
                var d1 = machineItem(row, 'diode_1', 86, 0, 'diode');
                var d2 = machineItem(row, 'diode_2', 90, 0, 'diode');
                var d3 = machineItem(row, 'diode_3', 86, 3, 'diode');
                var d4 = machineItem(row, 'diode_4', 90, 3, 'diode');
                machineLink(source, 0, d1, 1); machineLink(source, 1, d2, 1);
                machineLink(d1, 0, load, 0); machineLink(d2, 0, load, 0);
                machineLink(load, 1, d3, 1); machineLink(load, 1, d4, 1);
                machineLink(d3, 0, source, 0); machineLink(d4, 0, source, 1);
            }
        });
        function machineState(item) {
            var state = Registry.BLOCK.get(Id.parse(item.kind)).defaultBlockState();
            Object.keys(item.properties).forEach(function(name) {
                var property = state.getBlock().getStateDefinition().getProperty(name);
                if (!property) throw new Error('Missing block property ' + item.kind + '/' + name);
                var value = property.getValue(item.properties[name]);
                if (!value.isPresent()) throw new Error('Invalid block property ' + item.kind + '/' + name);
                state = state.setValue(property, value.get());
            });
            if (item.role === 'stator') {
                var Stator = Java.loadClass('com.george_vi.electroenergetics.content.rotor.StatorBlock');
                if (String(Stator.getRotorAxis(state)) !== 'x') state = state.cycle(Stator.ROLL);
                if (String(Stator.getRotorAxis(state)) !== 'x') throw new Error('Stator must align with X rotor axis');
            }
            return state;
        }
        function machineNotify(item) { var be = machineEntity(item); be.setChanged(); be.sendData(); }
        function machineVoltage(item, volts) {
            machineEntity(item).getBehaviour(Scroll.TYPE).setValue(volts * 1000);
            var device = machineDevice(item);
            device.voltage = volts; device.acFrequency = item.ac ? 20 : 0; device.phaseOffset = 0;
            machineNotify(item);
        }
        function machineLoad(item, ohms) { machineEntity(item).setResistance(ohms); machineNotify(item); }
        function machineDrive(item, rpm) { machineEntity(item).generatedSpeed.setValue(rpm); machineNotify(item); }
        // Include the support layer and rotor neighbours in the site check.
        var firstZ = circuitBench ? 64 : 8, lastZ = circuitBench ? 88 : 63;
        for (var mx = 78; mx <= 100; mx++) for (var mz = firstZ; mz <= lastZ; mz++) {
            for (var my = -60; my <= -57; my++) {
                var check = new Pos(mx, my, mz);
                if (!level.isLoaded(check)) throw new Error('Unloaded scene volume: ' + check);
                if (machineAction === 'setup' && !level.isEmptyBlock(check)) throw new Error('Occupied scene volume: ' + check + '; use observe');
            }
        }
        machineItems.forEach(function(item) {
            if (!Registry.BLOCK.containsKey(Id.parse(item.kind))) throw new Error('Missing registry entry: ' + item.kind);
            item.state = machineState(item); // An invalid state must leave the site available for a clean setup retry.
            if (machineAction !== 'setup') {
                var actual = level.getBlockState(machinePos(item));
                if (!actual.is(item.state.getBlock()) || !item.electrical && !machineEntity(item) && item.role !== 'stator') throw new Error('Fixture mismatch: ' + machinePos(item));
                Object.keys(item.properties).forEach(function(name) {
                    var property = actual.getBlock().getStateDefinition().getProperty(name);
                    if (String(actual.getValue(property)) !== String(item.state.getValue(property))) throw new Error('Fixture orientation/state mismatch: ' + machinePos(item) + '/' + name);
                });
                if (item.role === 'stator' && String(actual) !== String(item.state)) throw new Error('Stator alignment mismatch');
                if (item.electrical && !machineDevice(item)) throw new Error('Missing device: ' + machinePos(item));
            }
        });
        var machineLinksCreated = 0;
        if (machineAction === 'setup') {
            var floor = Registry.BLOCK.get(Id.parse('minecraft:smooth_stone')).defaultBlockState();
            for (var mx = 78; mx <= 100; mx++) for (var mz = firstZ; mz <= lastZ; mz++) level.setBlockAndUpdate(new Pos(mx, -60, mz), floor);
            // Wall components use their default north-facing orientation.
            machineItems.forEach(function(item) {
                if (item.electrical) level.setBlockAndUpdate(machinePos(item).south(), floor);
            });
            machineItems.forEach(function(item) {
                var block = item.state.getBlock(), at = machinePos(item);
                level.setBlockAndUpdate(at, item.state);
                block.setPlacedBy(level, at, item.state, null, new Stack(block.asItem()));
                if (item.electrical && !machineDevice(item)) throw new Error('Device registration failed: ' + at);
                if (item.role === 'source') machineVoltage(item, circuitBench ? 0 : 12);
                if (item.role === 'divider') {
                    machineEntity(item).getBehaviour(Scroll.TYPE).setValue(1000000);
                    machineDevice(item).resistance = 1000;
                    machineNotify(item);
                }
                if (item.role.indexOf('load') === 0 || item.role === 'ballast') machineLoad(item, 120);
                if (item.role === 'drive') machineDrive(item, 0);
            });
            machineRows.forEach(function(row) {
                if (row.name.indexOf('transformer_') === 0) {
                    // Ratio table indices 42, 29 and 55 select 1:1, 2:1 and 1:2, respectively.
                    machineEntity(row.dut).getBehaviour(Scroll.TYPE).setValue(row.name === 'transformer_down' ? 29 : 55);
                    machineDevice(row.dut).ratio = row.name === 'transformer_down' ? 2 : 0.5;
                    machineNotify(row.dut);
                } else if (row.name === 'regulator') {
                    machineEntity(row.dut).getBehaviour(Scroll.TYPE).setValue(12000);
                    var device = machineDevice(row.dut);
                    device.targetVoltage = 12; device.top = true; device.bottom = true; device.sliced = 0;
                    machineNotify(row.dut);
                }
            });
        } else if (machineAction === 'connect') {
            // Check every endpoint before wiring. Stop on a partially wired fixture to avoid duplicate
            // connections.
            machineWires.forEach(function(wire) {
                [new Node(wire.pinA, machinePos(wire.a)), new Node(wire.pinB, machinePos(wire.b))].forEach(function(node) {
                    if (!data.hasNode(node)) throw new Error('Terminal not registered; wait a game tick: ' + node);
                    if (!data.getConnections(node).isEmpty()) throw new Error('Fixture already or partially connected: ' + node);
                });
            });
            machineWires.forEach(function(wire) {
                var a = machinePos(wire.a), b = machinePos(wire.b);
                data.connect(new Node(wire.pinA, a), new Node(wire.pinB, b),
                    Wire.ofLength(Types.STANDARD.get(), Math.sqrt(a.distSqr(b)) + 1));
                machineLinksCreated++;
            });
        } else if (machineAction === 'transformer-unity' || machineAction === 'transformer-rated') {
            var transformers = machineRows.filter(function(row) { return row.name.indexOf('transformer_') === 0; });
            transformers.forEach(function(row) {
                var input = machineReading(machineDevice(row.dut), 'primary-voltage');
                if (!input || !(input.rmsVolts > 1) || !(machineDevice(row.source).voltage > 0))
                    throw new Error(row.name + ' needs an energized primary before switching turns');
            });
            transformers.forEach(function(row) {
                var unity = machineAction === 'transformer-unity', down = row.name === 'transformer_down';
                machineEntity(row.dut).getBehaviour(Scroll.TYPE).setValue(unity ? 42 : down ? 29 : 55);
                machineNotify(row.dut);
                if (machineDevice(row.dut).ratio !== (unity ? 1 : down ? 2 : 0.5))
                    throw new Error(row.name + ' turns control did not apply the selected ratio');
            });
        } else if (machineAction.indexOf('core-') === 0) {
            machineItems.forEach(function(item) {
                if (item.role !== 'primary' && item.role !== 'secondary') return;
                var doubled = item.role === 'primary' ? machineAction === 'core-down' : machineAction === 'core-up';
                machineEntity(item).getBehaviour(Scroll.TYPE).setValue(doubled ? 20 : 10);
                machineNotify(item);
            });
        } else if (machineAction === 'signal-high' || machineAction === 'signal-low') {
            var control = new Pos(88,-59,86);
            var redstone = Registry.BLOCK.get(Id.parse('minecraft:redstone_block'));
            if (!level.isEmptyBlock(control) && !level.getBlockState(control).is(redstone))
                throw new Error('Unexpected relay control block at ' + control);
            var air = Registry.BLOCK.get(Id.parse('minecraft:air'));
            level.setBlockAndUpdate(control,(machineAction === 'signal-high' ? redstone : air).defaultBlockState());
        } else if (machineAction === 'wiper-high' || machineAction === 'wiper-low') {
            machineRows.forEach(function(row) {
                // A downward-facing motor reverses the sign of configured speed on the Y shaft.
                if (row.drive) machineDrive(row.drive,machineAction === 'wiper-high' ? -128 : 128);
            });
        } else if (machineAction === 'start-three-phase') {
            // Power the instrument fixture separately from the other machine rows.
            machineRows.forEach(function(row) {
                if (row.drive) machineDrive(row.drive, row.name === 'generator_three_phase' ? 32 : 0);
                if (row.source) machineVoltage(row.source, 0);
            });
        } else if (machineAction === 'start' || machineAction === 'stop') {
            if (circuitBench && machineAction === 'start' && machineWires.some(function(wire) {
                return !data.isConnected(new Node(wire.pinA,machinePos(wire.a)),new Node(wire.pinB,machinePos(wire.b)));
            })) throw new Error('Complete bench wiring before start');
            machineRows.forEach(function(row) {
                if (row.drive) machineDrive(row.drive, machineAction === 'start' && !circuitBench ? 32 : 0);
                if (row.source) machineVoltage(row.source, machineAction === 'start' ? 12 : 0);
            });
        } else if (machineAction.indexOf('input-') === 0) {
            machineVoltage(machineRows[2].source, machineAction === 'input-low' ? 11 : machineAction === 'input-high' ? 14 : 12);
        } else if (machineAction.indexOf('load-') === 0) {
            // The 120 Ω ballast limits stall current.
            machineItems.forEach(function(item) {
                if (item.role.indexOf('load') === 0) machineLoad(item, machineAction === 'load-light' ? 240 : machineAction === 'load-heavy' ? 60 : 120);
            });
        }
        if (machineAction !== 'observe' && machineAction !== 'verify-machines') { data.deviceSD.setDirty(); data.setDirty(); }
        function machineReading(device, role) {
            var optional = data.ticker.electromagnetism$reading(MachineBranchIds.branchId(device, role));
            if (!optional.isPresent()) return null;
            var r = optional.get();
            return {meanVolts: r.meanVoltage(), rmsVolts: r.rmsVoltage(), peakVolts: r.peakVoltage(),
                meanAmps: r.meanCurrent(), rmsAmps: r.rmsCurrent(), watts: r.activePower(),
                absorbedJoules: r.totalAbsorbedEnergy(), returnedJoules: r.totalReturnedEnergy(),
                frequencyHz: r.frequency().isPresent() ? r.frequency().getAsDouble() : null,
                torqueNewtonMetres: r.torqueNewtonMetres().isPresent() ? r.torqueNewtonMetres().getAsDouble() : null,
                temperatureKelvin: r.temperatureKelvin().isPresent() ? r.temperatureKelvin().getAsDouble() : null,
                windowStart: r.windowStart(), windowEnd: r.windowEnd()};
        }
        if (machineAction === 'verify-machines') {
            machineRows.forEach(function(row) {
                var regulator = row.name === 'regulator';
                if (!regulator && row.name.indexOf('transformer_') !== 0) return;
                var dut = machineDevice(row.dut);
                var input = machineReading(dut, regulator ? 'regulator/input-voltage' : 'primary-voltage');
                var output = machineReading(dut, regulator ? 'regulator/output-voltage' : 'secondary-voltage');
                var load = machineReading(machineDevice(row.load), 'main');
                if (!input || !output || !load || input.windowEnd !== output.windowEnd || input.windowEnd !== load.windowEnd ||
                        Math.abs(input.windowEnd - level.getGameTime() * 0.05) > 0.051)
                    throw new Error(row.name + ' has no current accepted measurement window');
                var expected = regulator ? dut.targetVoltage : input.rmsVolts / dut.ratio;
                if (!(input.rmsVolts > 1 && expected > 0 && load.watts > 0 &&
                        Math.abs(output.rmsVolts / expected - 1) < 0.05 && Math.abs(load.rmsVolts / expected - 1) < 0.05))
                    throw new Error(row.name + ' expected ' + expected + ' V after settling; input=' + input.rmsVolts +
                            ', output=' + output.rmsVolts + ', load=' + load.rmsVolts + ' V, ' + load.watts + ' W');
                if (regulator) {
                    var bridge = machineReading(dut, 'regulator/return');
                    if (!bridge || bridge.windowEnd !== load.windowEnd || !(bridge.rmsAmps > 0.0001))
                        throw new Error('Powered regulator has no current through its N2-N3 return');
                }
            });
        }
        var machineProgress = data.ticker.electromagnetism$nativeProgress();
        return JSON.stringify({action: machineAction, fixture: circuitBench ? 'bench' : 'machines', dimension: 'minecraft:overworld', deviceY: -59,
            gameTime: level.getGameTime(), linksCreated: machineLinksCreated, expectedLinks: machineWires.length,
            status: String(data.ticker.electromagnetism$nativeStatus()),
            // AutoJS truncates long strings at 100,000 characters, including the
            // rest of this JSON result. Full domain timings are in the runtime scene.
            progress: machineProgress.isPresent() && machineProgress.get().domains().size() > 16
                ? 'Tick ' + machineProgress.get().tick() + ', domains ' + machineProgress.get().domains().size()
                : String(machineProgress),
            caughtUp: machineProgress.isPresent() && !machineProgress.get().domains().isEmpty() &&
                machineProgress.get().domains().stream().allMatch(function(domain) {
                    return domain.lastCompletedTick() === machineProgress.get().tick();
                }),
            blockers: String(data.ticker.electromagnetism$inspectInputs().blockers()),
            note: 'Observations are not a pass verdict. Compare later accepted windows after settling; null means unavailable, not zero.',
            scenarios: machineRows.map(function(row) { return {name: row.name, z: row.z, expected: row.expected}; }),
            devices: machineItems.map(function(item) {
                var device = item.electrical ? machineDevice(item) : null, be = machineEntity(item), readings = {};
                var roles = ['main'];
                if (item.kind === 'electroenergetics:transformer' || item.role === 'primary') roles = ['primary-voltage', 'secondary-voltage', 'primary-meter', 'secondary-meter', 'winding-heat/0', 'winding-heat/1'];
                if (item.role === 'secondary' || item.role === 'drive') roles = [];
                if (item.role === 'lamps') roles = ['main','indicator/1'];
                if (item.role === 'divider') roles = ['main','track/1'];
                if (item.kind === 'electroenergetics:voltage_regulator') roles = ['regulator/input-voltage', 'regulator/output-voltage', 'regulator/input-power', 'regulator/output-copper'];
                if (item.role === 'brush') roles = []; // Brush branches belong to the rotor assembly UUID.
                if (item.role === 'synchroscope') roles = ['sync/0', 'sync/1', 'sync/2', 'sync/3', 'sync/4', 'sync/5'];
                if (item.role === 'source') roles = item.ac
                    ? ['source/ac/' + Java.loadClass('java.lang.Double').toHexString(Math.PI / 2)] : ['source/dc'];
                if (device) roles.forEach(function(role) { readings[role] = machineReading(device, role); });
                var tag = new (Java.loadClass('net.minecraft.nbt.CompoundTag'))();
                if (device) device.write(tag);
                return {row: item.row, role: item.role, kind: item.kind, x: item.x, y: item.y, z: item.z,
                    state: String(level.getBlockState(machinePos(item))), settings: device ? String(tag) : null,
                    blockEntity: be ? String(be.saveWithoutMetadata(level.registryAccess())) : null,
                    shaftRpm: item.role === 'drive' || item.role === 'rotor' || item.kind === 'electroenergetics:white_electric_motor' ? be.getSpeed() : null,
                    displayedFrequencyHz: item.role === 'frequency' ? be.electromagnetism$getFrequency() : null,
                    phaseOffsetDegrees: item.role === 'synchroscope' ? be.electromagnetism$getPhaseOffset() : null,
                    validPhaseOrder: item.role === 'synchroscope' ? be.electromagnetism$isValidConnection() : null,
                    readings: readings};
            }),
            wiring: machineWires.map(function(wire) {
                var a = new Node(wire.pinA, machinePos(wire.a)), b = new Node(wire.pinB, machinePos(wire.b));
                return {row: wire.a.row, a: [wire.a.x, wire.a.z, wire.pinA], b: [wire.b.x, wire.b.z, wire.pinB], connected: data.isConnected(a, b)};
            })});
    }

/* Radio disabled.
    // Origin is the position of the broadcast antenna in the overworld. All offsets are in blocks.
    // connect on a later tick after setup. start selects the 50 Hz generator; input-normal selects the mic.
    // wired selects a direct RF cable; wireless selects antenna feeds. open/close switch the TX feed.
    function radioScene() {
        var action = typeof ceeSceneAction === 'undefined' ? 'observe' : ceeSceneAction;
        if (typeof ceeSceneOrigin === 'undefined') throw new Error('Specify -Origin x,y,z at device height');
        if (['layout','setup','connect','start','stop','input-normal','open','close','wired','wireless','reverse','forward','amplify','bias-off','rc-long','rc-normal','rx-off','rx-on','mute','observe'].indexOf(action) < 0)
            throw new Error('Unknown radio action ' + action);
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
        // CEE initializes device values on the first tick after placement.
        // Set the detector hold and amplifier coupling after registration.
        if (action==='connect') {
            device('cap').capacitance=3.3e-8;
            device('inputCap').capacitance=1e-6;
            device('outputCap').capacitance=1e-6;
        }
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
    }

*/
    var Pos = Java.loadClass('net.minecraft.core.BlockPos');
    var Registry = Java.loadClass('net.minecraft.core.registries.BuiltInRegistries');
    var Id = Java.loadClass('net.minecraft.resources.ResourceLocation');
    var Node = Java.loadClass('com.george_vi.electroenergetics.foundation.nodes.InWorldNode');
    var Wire = Java.loadClass('com.george_vi.electroenergetics.simulation.infrastructure.WireData');
    var Types = Java.loadClass('com.george_vi.electroenergetics.CEEWireTypes');
    var Scroll = Java.loadClass('com.simibubi.create.foundation.blockEntity.behaviour.scrollValue.ScrollValueBehaviour');
    var Stack = Java.loadClass('net.minecraft.world.item.ItemStack');
    var server = Java.loadClass('net.neoforged.neoforge.server.ServerLifecycleHooks').getCurrentServer();
    if (!server) throw new Error('No active server');
    var level = server.overworld();
    var data = Java.loadClass('com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData').load(level);

    switch (ceeScene) {
        case 'devices': return devicesScene();
        case 'machines': return machinesScene();
        // case 'radio': return radioScene();
        default: throw new Error('Unknown scene: ' + ceeScene);
    }
})();
