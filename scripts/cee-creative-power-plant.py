"""Run the creative plant benchmark against the local AutoJS server."""
import argparse
import json
import math
import sys
import time
from functools import partial
from pathlib import Path
from urllib.error import URLError
from urllib.request import Request, urlopen


SCENE = r"""
// Run setup in an empty, loaded area including the support layer, then connect on a later game
// tick. The origin is the northwest corner at device height in the overworld. Each consecutive
// pair of terminals defines one copper run.
var ceeWiringSamples, ceeLiftedWires;
(function () {
    var action = typeof ceeSceneAction === 'undefined' ? 'observe' : String(ceeSceneAction);
    if(action==='next-sample') {
        if(!ceeWiringSamples)throw new Error('No wiring sample window');
        return JSON.stringify(ceeWiringSamples.rows.shift() || null);
    }
    var windowFault=ceeWireFault;
    var scenario = typeof ceeScenario === 'undefined' ? 'plant' : String(ceeScenario);
    var shorted = scenario === 'half-wave-short';
    // Both open faults reuse the intact six-pulse bridge. Lift one real copper run under load.
    var openWire = scenario === 'full-wave-phase-open' ? ['txA.2','lowA.0'] :
        scenario === 'full-wave-load-open' ? ['highC.0','load.0'] : null;
    var rectifier = shorted || !!openWire || scenario === 'full-wave';
    var dc = scenario === 'dc-fault-bench';
    if (!rectifier && !dc && scenario !== 'plant') throw new Error('Unknown scenario '+scenario);
    var origin = typeof ceeSceneOrigin === 'undefined' ? [shorted ? 144 : rectifier ? 160 : 112, -59, 8] : ceeSceneOrigin;
    if (origin.length !== 3 || origin.some(function(v){return typeof v !== 'number' || !isFinite(v) || v !== Math.floor(v);}))
        throw new Error('Origin requires three integer block coordinates');
    var items = [], byName = {}, wires = [], nets = {}, assigned = {};
    var em = 'electromagnetism:', cee = 'electroenergetics:';
    function part(name, kind, x, z, pins, props, y) {
        if (byName[name]) throw new Error('Duplicate device ' + name);
        var item = {name:name, kind:kind.indexOf(':') < 0 ? cee + kind : kind,
            x:x, y:y || 0, z:z, pins:pins, props:props || {}};
        items.push(item); byName[name] = item;
        return item;
    }
    function ballast(name, x, z, ohms) {
        part(name, 'creative_resistor', x, z, 2).ohms = ohms;
    }
    function net(name, list) {
        var ends = list.split(' ');
        nets[name] = ends;
        ends.forEach(function (end, i) {
            var fields = end.split('.'), item = byName[fields[0]], pin = Number(fields[1]);
            if (!item || fields.length !== 2 || pin < 0 || pin >= item.pins || pin !== Math.floor(pin) || assigned[end])
                throw new Error('Invalid or repeated terminal ' + end + ' in ' + name);
            assigned[end] = name;
            if (i) {
                if (ends[i - 1].split('.')[0] === fields[0]) throw new Error('Same-block wire in '+name);
                wires.push([ends[i - 1], end]);
            }
        });
    }

    function plantLayout() {
    // The two stators face the rotor from opposite sides.
    part('drive','create:creative_motor',1,3,0,{facing:'east'});
    part('rotor','alternator_rotor',2,3,0,{axis:'x'});
    part('magnet','stator',2,4,0,{facing:'north',roll:'true'});
    part('field',em+'excitation_stator',2,2,2,{facing:'south',roll:'true'});
    part('brush','three_phase_alternator_brushes',3,3,4,{facing:'east'});
    part('exciter','creative_battery',1,0,2,{ac:'false'});
    part('frequency','frequency_meter',5,3,2,{facing:'north'});
    part('sync','synchroscope',7,3,6,{facing:'north'});
    part('transformer','transformer',9,3,4);
    part('coil',em+'heating_coil',5,6,2);
    part('inductor','inductor',7,6,2);
    part('lamp','bulb',9,6,2);
    net('phase A','brush.1 frequency.0 sync.0 transformer.0 sync.3');
    net('phase B','brush.2 sync.1 coil.0 sync.4');
    net('phase C','brush.3 sync.2 inductor.0 sync.5');
    net('AC neutral','brush.0 coil.1 lamp.1 frequency.1 transformer.1');
    net('phase C lighting','inductor.1 lamp.0');

    // The isolated secondary feeds the bridge and LC filter.
    part('d1',em+'high_voltage_rectifier',11,2,2);
    part('d2',em+'high_voltage_rectifier',13,2,2);
    part('d3','diode',11,5,2); part('d4','diode',13,5,2);
    part('choke',em+'power_choke',15,2,2);
    part('capacitor','capacitor',17,2,2);
    part('meter','energy_meter',19,2,4);
    part('ammeter','ammeter',21,2,2);
    part('fuse','fuse',23,2,2);
    net('secondary A','transformer.2 d1.1 d3.0');
    net('secondary B','transformer.3 d2.1 d4.0');
    net('rectified positive','d1.0 d2.0 choke.0');
    net('filtered positive','choke.1 capacitor.0 meter.0');
    net('rectified return','d3.1 d4.1 capacitor.1 meter.1');
    net('meter output','meter.2 ammeter.0');
    net('fused feeder','ammeter.1 fuse.0');

    // The 60 V auxiliary supply powers excitation and a separately ballasted 56 V reference. With
    // 220 Ω the Zener dissipates about 1 W.
    ballast('referenceBallast',4,0,220);
    part('zener',em+'zener_diode',7,0,2); part('referenceMeter','voltmeter',9,0,2);
    net('excitation positive','exciter.0 field.0 referenceBallast.0');
    net('clamped reference','referenceBallast.1 zener.0 referenceMeter.0');
    net('excitation return','exciter.1 field.1 zener.1 referenceMeter.1');

    // The divider drives complementary switches. Relay coil and contact share the DC distribution
    // network, with a flyback diode across the coil.
    part('divider','redstone_potentiometer',22,6,3);
    part('nmos',em+'n_mosfet',19,8,3); part('pmos',em+'p_mosfet',25,8,3);
    part('relay','relay',17,8,4); part('flyback','diode',15,8,2);
    part('buzzer','buzzer',25,11,2);
    ballast('motorBallast',15,11,120); part('motor','white_electric_motor',13,11,2);
    ballast('chargeBallast',21,11,220); part('cell','accumulator',23,11,2);
    ballast('baseBallast',19,11,4700);
    part('npn',em+'npn_transistor',17,14,3);
    part('indicator','indicator_bulb',15,14,2,{side:'0'});
    ballast('pnpBase',23,14,4700); part('pnp',em+'pnp_transistor',25,14,3);
    ballast('bellBallast',23,17,120); part('bell',em+'electric_bell',21,17,2);
    ballast('lampBallast',15,17,120); part('fixture',em+'light_fixture',17,17,2);
    part('dcMeter','voltmeter',19,14,2);
    net('DC distribution','fuse.1 divider.0 pmos.2 pnp.2 chargeBallast.0 dcMeter.0 indicator.0 relay.2 flyback.0 relay.0');
    net('DC return','meter.3 nmos.2 motor.1 fixture.1 npn.2 bell.1 dcMeter.1 cell.1 buzzer.1 divider.2');
    net('wiper','divider.1 pmos.0 pnpBase.0 baseBallast.0 nmos.0');
    net('relay driver','nmos.1 relay.1 flyback.1');
    net('motor and lighting contact','relay.3 motorBallast.0 lampBallast.0');
    net('motor load','motorBallast.1 motor.0'); net('lamp load','lampBallast.1 fixture.0');
    net('charge limiter','chargeBallast.1 cell.0');
    net('complementary buzzer','pmos.1 buzzer.0');
    net('indicator bias','baseBallast.1 npn.0'); net('indicator sink','npn.1 indicator.1');
    net('bell bias','pnpBase.1 pnp.0'); net('bell driver','pnp.1 bellBallast.0');
    net('bell load','bellBallast.1 bell.0');
    }

    var faultWire = ['lowC.1','brush.0'];
    function rectifierLayout() {
        part('drive','create:creative_motor',2,0,0,{facing:'south'},1);
        part('rotor','alternator_rotor',2,1,0,{axis:'z'},1);
        part('brush','three_phase_alternator_brushes',2,2,4,{facing:'south'},1);
        part('west','stator',1,1,0,{facing:'east',roll:'true'},1);
        part('east','stator',3,1,0,{facing:'west',roll:'true'},1);
        part('bottom','stator',2,1,0,{facing:'up',roll:'false'});
        part('top','stator',2,1,0,{facing:'down',roll:'false'},2);
        var phases=['A','B','C'];
        if (!shorted) ballast('load',2,10,1000);
        phases.forEach(function(phase,index) {
            var tx='tx'+phase, low='low'+phase, high='high'+phase;
            part(tx,'transformer',1+index,3,4,{facing:'south'});
            var kind=shorted && phase!=='B' ? 'diode' : em+'high_voltage_rectifier';
            part(low,kind,1+index,phase==='B' ? 6 : 7,2,{
                facing:'up',roll:phase==='B' ? 'false' : 'true',flip:phase==='C' ? 'true' : 'false'
            });
            if (!shorted) part(high,kind,1+index,9,2,{facing:'up'});
            net('primary '+phase,'brush.'+(index+1)+' '+tx+'.1');
            net('secondary '+phase,tx+'.2 '+low+'.0'+(shorted ? '' : ' '+high+'.1'));
        });
        // Keep the six neutral wires and the triangle of anode connections. Daisy-chaining would
        // change the copper resistance.
        var neutral=['brush.0','txA.0','txB.0','txC.0','txA.3','txB.3','txC.3'];
        nets.neutral=neutral;
        neutral.forEach(function(end,i){assigned[end]='neutral';if(i)wires.push([neutral[0],end]);});
        net('negative','lowA.1 lowB.1 lowC.1'+(shorted ? '' : ' load.1'));
        if (shorted) wires.push(['lowA.1','lowC.1']);
        else net('positive','highA.0 highB.0 highC.0 load.0');
    }
    function dcLayout() {
        part('exciter','creative_battery',1,1,2,{ac:'false'});
        part('aux','creative_battery',1,5,2,{ac:'false'});
        ballast('feed',3,1,100); ballast('auxFeed',3,5,100);
        ballast('load',5,1,120); ballast('charge',7,1,100); ballast('coilFeed',9,1,100);
        part('cap','capacitor',7,5,2); part('coil','inductor',9,5,2);
        part('diode','diode',11,1,2); ballast('diodeLoad',11,5,120);
        net('main source','exciter.0 feed.0'); net('auxiliary source','aux.0 auxFeed.0');
        net('standby','auxFeed.1');
        net('positive','feed.1 load.0 charge.0 coilFeed.0 diode.1');
        net('return','exciter.1 load.1 cap.1 coil.1 diodeLoad.1 aux.1');
        net('RC','charge.1 cap.0'); net('RL','coilFeed.1 coil.0');
        net('diode load','diode.0 diodeLoad.0');
    }
    if (rectifier) rectifierLayout(); else if (dc) dcLayout(); else plantLayout();

    var width = rectifier ? 5 : dc ? 13 : 27, depth = rectifier ? 12 : dc ? 7 : 19, control = [22,0,5];
    var kinds = {}, occupied = {}, supports = {};
    function key(x,y,z) { return [x,y,z].join(','); }
    items.forEach(function (i) {
        var k = key(i.x,i.y,i.z);
        if (occupied[k] || i.x<0 || i.x>=width || i.z<0 || i.z>=depth-1) throw new Error('Layout collision: '+k);
        occupied[k] = i.name; kinds[i.kind] = true;
        for (var pin=0;pin<i.pins;pin++) if (!assigned[i.name+'.'+pin]) throw new Error('Unwired '+i.name+'.'+pin);
    });
    items.forEach(function (i) {
        var k = key(i.x,i.y,i.z+1);
        if (i.pins && !occupied[k] && k!==control.join(',')) supports[k]=[i.x,i.y,i.z+1];
    });
    var summary = {action:action,scenario:scenario,origin:origin,dimensions:[width,rectifier ? 4 : 3,depth],blocks:items.length,
        blockTypes:Object.keys(kinds).length,wires:wires.length};
    if (shorted || openWire) summary.liveFaultWire=openWire || faultWire;
    if (action==='layout') {summary.devices=items; summary.nets=nets; summary.connections=wires; return JSON.stringify(summary);}
    if (['inspect','setup','connect','observe','benchmark','sample-window','start','stop','signal-high','signal-low'].indexOf(action)<0 && !((shorted || openWire) && action==='fault') && !(openWire && action==='repair') && !(ceeWireFault && (action==='apply-wiring' || action==='restore-wiring')))
        throw new Error('Unknown action '+action);
    if (rectifier && action.indexOf('signal-')===0) throw new Error('No control signal on '+scenario);
    var Pos=Java.loadClass('net.minecraft.core.BlockPos'), Registry=Java.loadClass('net.minecraft.core.registries.BuiltInRegistries');
    var Id=Java.loadClass('net.minecraft.resources.ResourceLocation'), Stack=Java.loadClass('net.minecraft.world.item.ItemStack');
    var Node=Java.loadClass('com.george_vi.electroenergetics.foundation.nodes.InWorldNode');
    var Wire=Java.loadClass('com.george_vi.electroenergetics.simulation.infrastructure.WireData');
    var Types=Java.loadClass('com.george_vi.electroenergetics.CEEWireTypes');
    var Scroll=Java.loadClass('com.simibubi.create.foundation.blockEntity.behaviour.scrollValue.ScrollValueBehaviour');
    var BranchIds=Java.loadClass('com.electromagnetism.integration.cee.BranchIds');
    var server=Java.loadClass('net.neoforged.neoforge.server.ServerLifecycleHooks').getCurrentServer();
    if (!server) throw new Error('Run this script on the server side');
    var level=server.overworld(), data=Java.loadClass('com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData').load(level);
    function pos(x,y,z){return new Pos(origin[0]+x,origin[1]+y,origin[2]+z);}
    function at(i){return pos(i.x,i.y,i.z);}
    function device(i){return data.deviceSD.getDevice(at(i));}
    function entity(i){return level.getBlockEntity(at(i));}
    function block(id){if(!Registry.BLOCK.containsKey(Id.parse(id)))throw new Error('Missing block '+id);return Registry.BLOCK.get(Id.parse(id));}
    function setting(i,value){var be=entity(i);be.getBehaviour(Scroll.TYPE).setValue(value);be.setChanged();be.sendData();}
    function voltage(v,i){i=i || byName.exciter;setting(i,v*1000);device(i).voltage=v;device(i).acFrequency=0;device(i).phaseOffset=0;}
    function speed(v){var be=entity(byName.drive);be.generatedSpeed.setValue(v);be.setChanged();be.sendData();}
    if(windowFault && windowFault.captureEvent){
        var folder=Java.loadClass('java.lang.System').getenv('EM_TICK_CAPTURE_DIR');
        if(folder){
            var eventName=String(windowFault.captureEvent);
            if(!/^[a-z0-9-]+$/.test(eventName))throw new Error('Invalid capture event name');
            var marker=Java.loadClass('java.nio.file.Paths').get(folder).resolve('event');
            Java.loadClass('java.nio.file.Files').writeString(marker,eventName+'-'+level.getGameTime());
        }
    }
    var switchPos=pos(control[0],control[1],control[2]), red=block('minecraft:redstone_block');
    // Allow the remaining sources to be isolated after partial removal or damage.
    var samplingOwner=scenario+'/'+origin.join('/');
    if(windowFault && windowFault.samples && ceeWiringSamples && ceeWiringSamples.active &&
            ceeWiringSamples.owner!==samplingOwner)throw new Error('Sampling still active at '+ceeWiringSamples.owner);
    function stopSampling(){
        if(ceeWiringSamples && ceeWiringSamples.active && ceeWiringSamples.owner===samplingOwner){
            Java.loadClass('net.neoforged.neoforge.common.NeoForge').EVENT_BUS.unregister(ceeWiringSamples.listener);
            ceeWiringSamples.active=false;
        }
    }
    if(action==='stop'){
        stopSampling();
        summary.stopped=[];summary.unavailable=[];
        (rectifier ? ['drive'] : dc ? ['exciter','aux'] : ['drive','exciter']).forEach(function(name){
            var i=byName[name];
            if(!level.isLoaded(at(i)) || !level.getBlockState(at(i)).is(block(i.kind)) || !entity(i) || (i.pins && !device(i))) summary.unavailable.push(name);
            else {if(name==='drive')speed(0);else voltage(0,i);summary.stopped.push(name);}
        });
        if(ceeWireFault && ceeWireFault.add){
            var Connection=Java.loadClass('com.george_vi.electroenergetics.foundation.nodes.InWorldNodeConnection');
            var endpoint=function(key){
                var parts=key.split('.'), item=byName[parts[0]], pin=Number(parts[1]);
                if(!item || parts.length!==2 || pin<0 || pin>=item.pins)throw new Error('Invalid fixture terminal '+key);
                return new Node(pin,at(item));
            };
            ceeWireFault.add.forEach(function(w){
                if(wires.some(function(base){return sameWire(w,base);}))throw new Error('Refusing to remove normal wire '+w);
                var a=endpoint(w[0]), b=endpoint(w[1]);
                if(data.isConnected(a,b))data.removeConnection(new Connection(a,b));
                if(data.isConnected(a,b))throw new Error('Could not remove temporary wire '+w);
            });
        }
        if(shorted){
            var a=new Node(1,at(byName.lowC)), b=new Node(0,at(byName.brush));
            if(data.isConnected(a,b)){
                var Connection=Java.loadClass('com.george_vi.electroenergetics.foundation.nodes.InWorldNodeConnection');
                data.removeConnection(new Connection(a,b));
                if(data.isConnected(a,b))throw new Error('Could not open fault wire');
            }
        }
        return JSON.stringify(summary);
    }
    var bulbId=Id.parse(em+'lv_light_bulb');
    if (!Registry.ITEM.containsKey(bulbId)) throw new Error('Missing LV bulb');
    items.forEach(function(i){
        i.state=block(i.kind).defaultBlockState();
        Object.keys(i.props).forEach(function(k){
            var p=i.state.getBlock().getStateDefinition().getProperty(k);
            if(!p || !p.getValue(i.props[k]).isPresent())throw new Error(i.name+' invalid state '+k);
            i.state=i.state.setValue(p,p.getValue(i.props[k]).get());
        });
        if(rectifier && i.kind===cee+'stator'){
            var Stator=Java.loadClass('com.george_vi.electroenergetics.content.rotor.StatorBlock');
            if(String(Stator.getRotorAxis(i.state))!=='z')i.state=i.state.cycle(Stator.ROLL);
        }
    });
    var x,y,z,empty=true;
    for(x=0;x<width;x++)for(z=0;z<depth;z++)for(y=-1;y<=(rectifier ? 2 : 1);y++){
        var here=pos(x,y,z);
        if(level.isOutsideBuildHeight(here) || !level.isLoaded(here))throw new Error('Outside loaded build area '+here);
        if(action==='setup' && !level.isEmptyBlock(here))throw new Error('Occupied footprint '+here);
        if(action==='inspect' && empty && !level.isEmptyBlock(here))empty=false;
    }
    if(action==='inspect')return JSON.stringify({empty:empty,tick:level.getGameTime()});
    if(action==='setup'){
        var floor=block('minecraft:smooth_stone').defaultBlockState();
        for(x=0;x<width;x++)for(z=0;z<depth;z++)level.setBlockAndUpdate(pos(x,-1,z),floor);
        Object.keys(supports).forEach(function(k){var a=supports[k];level.setBlockAndUpdate(pos(a[0],a[1],a[2]),floor);});
        var placer=Java.loadClass('net.neoforged.neoforge.common.util.FakePlayerFactory').getMinecraft(level);
        items.forEach(function(i){
            var p=at(i), b=i.state.getBlock();
            if(!level.setBlockAndUpdate(p,i.state))throw new Error('Placement failed '+i.name+' '+p);
            b.setPlacedBy(level,p,i.state,placer,new Stack(b.asItem()));
            if(i.pins && !device(i))throw new Error('Device registration failed '+i.name);
            if(i.name==='drive')speed(0);
            if(i.name==='exciter' || i.name==='aux')voltage(0,i);
            if(i.ohms){entity(i).setResistance(i.ohms);entity(i).setChanged();entity(i).sendData();}
            if(i.name==='divider'){setting(i,1000000);device(i).resistance=1000;}
            if(i.kind===cee+'transformer'){setting(i,42);device(i).ratio=1;}
            if(i.name==='fixture')device(i).setInstalledBulb(Registry.ITEM.get(bulbId),null);
        });
        summary.tick=level.getGameTime();
        return JSON.stringify(summary);
    }
    var nodes={};
    items.forEach(function(i){
        var actual=level.getBlockState(at(i));
        if(!actual.is(i.state.getBlock()) || (i.pins && !device(i)))throw new Error('Missing or replaced '+i.name+' at '+at(i));
        Object.keys(i.props).forEach(function(k){
            var p=actual.getBlock().getStateDefinition().getProperty(k);
            if(String(actual.getValue(p))!==String(i.state.getValue(p)))throw new Error('Changed orientation: '+i.name+'/'+k);
        });
        for(var n=0;n<i.pins;n++){
            var node=new Node(n,at(i));
            if(!data.hasNode(node)) throw new Error('Terminal unavailable '+i.name+'.'+n+'; wait a tick after setup');
            nodes[i.name+'.'+n]=node;
        }
    });
    var missing=[], counts={};
    wires.forEach(function(w){
        if(data.isConnected(nodes[w[0]],nodes[w[1]])){w.forEach(function(e){counts[e]=(counts[e]||0)+1;});}
        else missing.push(w);
    });
    if(shorted){
        summary.faultClosed=data.isConnected(nodes[faultWire[0]],nodes[faultWire[1]]);
        if(summary.faultClosed)faultWire.forEach(function(e){counts[e]=(counts[e]||0)+1;});
    }
    function connected(w){return data.isConnected(nodes[w[0]],nodes[w[1]]);}
    function sameWire(a,b){return (a[0]===b[0] && a[1]===b[1]) || (a[0]===b[1] && a[1]===b[0]);}
    if(ceeWireFault){
        ceeWireFault.remove.concat(ceeWireFault.add).forEach(function(w,index){
            if(!nodes[w[0]] || !nodes[w[1]] || w[0].split('.')[0]===w[1].split('.')[0] ||
                wires.some(function(base){return sameWire(w,base);}) !== (index<ceeWireFault.remove.length))
                throw new Error('Invalid fault wire '+w);
        });
        summary.addedFaultWires=ceeWireFault.add.filter(connected);
        summary.addedFaultWires.forEach(function(w){w.forEach(function(e){counts[e]=(counts[e]||0)+1;});});
    }
    Object.keys(nodes).forEach(function(e){
        if(data.getConnections(nodes[e]).size()!==(counts[e]||0))throw new Error('Unexpected external wire at '+e);
    });
    var beforeStorage=null;
    if(action==='apply-wiring' || action==='restore-wiring'){
        if(missing.some(function(w){return !ceeWireFault.remove.some(function(f){return sameWire(w,f);});}))
            throw new Error('Unrelated missing wire; cannot switch this fixture');
        var applying=action==='apply-wiring';
        beforeStorage=storageReadings();
        var remove=applying ? ceeWireFault.remove : ceeWireFault.add;
        var add=applying ? ceeWireFault.add : ceeWireFault.remove;
        var Connection=Java.loadClass('com.george_vi.electroenergetics.foundation.nodes.InWorldNodeConnection');
        var key=scenario+'/'+origin.join(',')+'/'+JSON.stringify(ceeWireFault.remove);
        if(typeof ceeLiftedWires==='undefined')ceeLiftedWires={};
        if(applying && !ceeLiftedWires[key]){
            var originals={};
            remove.forEach(function(w){
                var entry=data.wireSimulationState.getConnection(new Connection(nodes[w[0]],nodes[w[1]]));
                if(!entry)throw new Error('Missing original wire '+w);
                originals[w.join('/')]=entry.wireData;
            });
            ceeLiftedWires[key]=originals;
        }
        remove.forEach(function(w){
            if(connected(w))data.removeConnection(new Connection(nodes[w[0]],nodes[w[1]]));
            if(connected(w))throw new Error('Could not open '+w);
        });
        add.forEach(function(w){
            var a=nodes[w[0]], b=nodes[w[1]];
            if(!connected(w)){
                var wire=applying ? Wire.ofLength(Types.STANDARD.get(),Math.sqrt(a.sourcePos().distSqr(b.sourcePos()))+1)
                    : ceeLiftedWires[key][w.join('/')];
                data.connect(a,b,wire);
            }
            if(!connected(w))throw new Error('Could not connect '+w);
            if(!applying){
                var original=ceeLiftedWires[key][w.join('/')];
                var restored=data.wireSimulationState.getConnection(new Connection(a,b)).wireData;
                var types=Java.loadClass('java.util.Collections').singleton(original.wireType());
                if(restored.length!==original.length || !types.contains(restored.wireType()))
                    throw new Error('Restored wire type or length changed at '+w);
            }
        });
        if(!applying)delete ceeLiftedWires[key];
        missing=wires.filter(function(w){return !connected(w);});
        summary.addedFaultWires=ceeWireFault.add.filter(connected);
        if(!ceeWireFault.samples)return JSON.stringify({tick:level.getGameTime()});
    }
    if(action==='connect'){
        if((!rectifier && device(byName.exciter).voltage!==0) || (dc ? device(byName.aux).voltage!==0 : entity(byName.drive).getSpeed()!==0))throw new Error('Stop sources before wiring');
        missing.forEach(function(w){
            var a=nodes[w[0]],b=nodes[w[1]];
            data.connect(a,b,Wire.ofLength(Types.STANDARD.get(),Math.sqrt(a.sourcePos().distSqr(b.sourcePos()))+1));
            if(!data.isConnected(a,b))throw new Error('Wire refused '+w.join(' -> '));
        });
        summary.added=missing.length;return JSON.stringify(summary);
    }
    if(openWire && (action==='fault' || action==='repair')){
        if(missing.some(function(w){return w[0]!==openWire[0] || w[1]!==openWire[1];}))
            throw new Error('Unexpected missing wire before switching '+openWire.join(' -> '));
        var a=nodes[openWire[0]], b=nodes[openWire[1]];
        if(action==='fault'){
            if(entity(byName.rotor).getSpeed()!==256)throw new Error('Rotor must be at 256 rpm before opening the wire');
            if(data.isConnected(a,b)){
                var Connection=Java.loadClass('com.george_vi.electroenergetics.foundation.nodes.InWorldNodeConnection');
                data.removeConnection(new Connection(a,b));
            }
        }else if(!data.isConnected(a,b)){
            data.connect(a,b,Wire.ofLength(Types.STANDARD.get(),Math.sqrt(a.sourcePos().distSqr(b.sourcePos()))+1));
        }
        if(data.isConnected(a,b)!==(action==='repair'))throw new Error('Wire switch failed '+openWire.join(' -> '));
        summary.tick=level.getGameTime();
        return JSON.stringify(summary);
    }
    if(action!=='observe' && action!=='benchmark' && action!=='apply-wiring' && missing.length)throw new Error('Missing '+missing.length+' wires; run connect');
    if(action==='start'){
        if(dc){voltage(12);voltage(6,byName.aux);}
        else {if(!rectifier)voltage(60);speed(shorted ? 32 : rectifier ? 256 : 128);}
    }
    if(shorted && action==='fault' && !summary.faultClosed){
        if(entity(byName.rotor).getSpeed()!==32)throw new Error('Rotor must be at 32 rpm before closing the fault');
        var a=nodes[faultWire[0]],b=nodes[faultWire[1]];
        data.connect(a,b,Wire.ofLength(Types.STANDARD.get(),Math.sqrt(a.sourcePos().distSqr(b.sourcePos()))+1));
        summary.faultClosed=data.isConnected(a,b);
        if(!summary.faultClosed)throw new Error('Fault wire refused');
    }
    if(action==='signal-high' || action==='signal-low'){
        if(!level.isEmptyBlock(switchPos) && !level.getBlockState(switchPos).is(red))throw new Error('Control position occupied');
        if(action==='signal-high')level.setBlockAndUpdate(switchPos,red.defaultBlockState());
        else if(level.getBlockState(switchPos).is(red))level.removeBlock(switchPos,false);
    }
    function reading(name,role){
        var owner=device(byName[name]);
        if(!owner)return null;
        var id=name==='meter' ? BranchIds.meterBranchId(owner,0) : BranchIds.branchId(owner,role);
        if(summary.branchDomains){
            var domain=data.ticker.electromagnetism$solvingDomain(id);
            summary.branchDomains[name+'/'+role]=domain.isPresent()?String(domain.get()):null;
        }
        var v=data.ticker.electromagnetism$reading(id);
        if(!v.isPresent())return null;
        var r=v.get();
        return {from:r.windowStart(),to:r.windowEnd(),endV:r.endVoltage(),meanV:r.meanVoltage(),rmsV:r.rmsVoltage(),rmsA:r.rmsCurrent(),
            endA:r.endCurrent(),meanA:r.meanCurrent(),phase:r.phase().isPresent()?r.phase().getAsDouble():null,
            watts:r.activePower(),absorbedJ:r.totalAbsorbedEnergy(),workJ:r.absorbedEnergy()-r.returnedEnergy(),
            dissipatedJ:r.dissipatedEnergy(),
            kelvin:r.temperatureKelvin().isPresent()?r.temperatureKelvin().getAsDouble():null};
    }
    function storageReadings(){
        if(dc)return {cap:reading('cap','main'),coil:reading('coil','main')};
        var result={};
        ['A','B','C'].forEach(function(p){
            var tx='tx'+p;
            result['winding'+p]=reading(tx,'main');
            result['copper'+p]=reading(tx,'winding-heat/1');
            result['meter'+p]=reading(tx,'secondary-meter');
        });
        return result;
    }
    summary.missing=missing;summary.tick=level.getGameTime();
    summary.status=String(data.ticker.electromagnetism$nativeStatus());
    summary.blockers=String(data.ticker.electromagnetism$inspectInputs().blockers());
    if(!dc) summary.rpm=entity(byName.rotor).getSpeed();
    if(rectifier || dc){
        var fixtureBranches={}, fixtureIds=[], fixtureRecipients={}, windingModels={}, rectifierRatings={};
        var fixtureOwners={};
        if(windowFault && windowFault.samples){
            items.forEach(function(i){
                if(i.pins && device(i))fixtureOwners[String(device(i).electromagnetism$nativeIdentity())]=i.name;
            });
            var frame=data.ticker.electromagnetism$captureInputs();
            frame.branches().forEach(function(b){
                var owner=fixtureOwners[String(b.positive().device())] || fixtureOwners[String(b.negative().device())];
                if(owner){
                    var target=frame.recipients().branches().get(b.id()), wire=frame.recipients().wires().get(b.id());
                    var recipient=target ? fixtureOwners[String(target)] : null;
                    fixtureBranches[String(b.id())]=wire ? 'wire/'+String(b.id()) : recipient || owner;
                    fixtureRecipients[String(b.id())]=wire ? String(wire) : String(target || b.positive().device());
                    fixtureIds.push(b.id());
                }
                if(owner && String(b.model())==='rated_rectifier'){
                    rectifierRatings[String(b.id())]=Number(b.parameters().get('ratedWatts'));
                } else if(owner && String(b.model())==='stud_rectifier'){
                    var stud=b.parameters(), amps=Number(stud.get('forwardAmperes'));
                    rectifierRatings[String(b.id())]=amps*(Number(stud.get('thresholdVolts'))+
                        amps*Number(stud.get('forwardOhms')));
                }
                if(owner && !dc && String(b.model())==='tapped_transformer'){
                    var model=b.parameters();
                    windingModels[owner]={magnetizing:Number(model.get('magnetizingHenries')),
                        leakage:Number(model.get('leakageHenries')),gain:Number(model.get('secondaryTurnsPerPrimaryTurn'))};
                }
            });
        }
        var sample=function(){
            summary.nanoTime=Number(Java.loadClass('java.lang.System').nanoTime());
            summary.tick=level.getGameTime();
            summary.missing=wires.filter(function(w){return !connected(w);});
            if(shorted)summary.faultClosed=connected(faultWire);
            if(windowFault)summary.addedFaultWires=windowFault.add.filter(connected);
            if(!dc)summary.rpm=entity(byName.rotor).getSpeed();
            summary.branchDomains={};
            fixtureIds.forEach(function(id){
                var domain=data.ticker.electromagnetism$solvingDomain(id);
                summary.branchDomains[String(id)]=domain.isPresent()?String(domain.get()):null;
            });
            summary.readings={};
            if(dc){
                summary.farads=device(byName.cap).capacitance;
                summary.henries=device(byName.coil).inductance;
                summary.sourceVolts=[device(byName.exciter).voltage,device(byName.aux).voltage];
                items.forEach(function(i){
                    summary.readings[i.name]=reading(i.name,i.kind===cee+'creative_battery' ? 'source/dc' : i.name==='diode' ? 'junction' : 'main');
                });
            }else{
                summary.excitation=entity(byName.rotor).electromagnetism$permanentExcitation();
                ['A','B','C'].forEach(function(p){
                    summary.readings['primary'+p]=reading('tx'+p,'primary-voltage');
                    summary.readings['tx'+p]=reading('tx'+p,'secondary-voltage');
                    summary.readings['low'+p]=reading('low'+p,'junction');
                    if(!shorted)summary.readings['high'+p]=reading('high'+p,'junction');
                });
                if(!shorted)summary.readings.load=reading('load','main');
                if(!shorted && windowFault && windowFault.samples){
                    var stored=storageReadings();
                    Object.keys(stored).forEach(function(k){summary.readings[k]=stored[k];});
                    summary.windingModels=windingModels;
                }
            }
            summary.events=[];
            if(windowFault && windowFault.samples){
                data.ticker.electromagnetism$protectionDeliveries().forEach(function(d){
                    var event=d.event(), owner=String(d.session());
                    if(!fixtureBranches[String(event.branch())])return;
                    var frame=data.ticker.electromagnetism$captureInputs();
                    var present=frame.branches().stream().anyMatch(function(b){return b.id().equals(event.branch());});
                    summary.events.push({session:owner,recipient:fixtureBranches[String(event.branch())],
                        binding:fixtureRecipients[String(event.branch())],id:String(event.id()),branch:String(event.branch()),
                        time:event.time(),boundary:d.boundarySeconds(),outcome:String(d.outcome()),
                        storedJoules:event.storedJoules(),temperatureKelvin:event.temperatureKelvin(),
                        ratedWatts:rectifierRatings[String(event.branch())],
                        action:String(event.action()),present:present});
                });
            }
            summary.domains=[];
            var report=data.ticker.electromagnetism$nativeProgress();
            if(report.isPresent()){
                summary.captureMs=report.get().captureNanos()/1e6;
                summary.captureToDeliveryMs=report.get().captureToDeliveryNanos()/1e6;
                summary.status=String(report.get().diagnostic().status());
                report.get().domains().forEach(function(d){
                    summary.domains.push({session:String(d.session()),tick:d.tick(),completed:d.lastCompletedTick(),
                        skips:d.consecutiveSkips(),solveMs:d.lastSolveNanos()/1e6,nativeMs:d.nativeNanos()/1e6,queueMs:d.queueNanos()/1e6,waitMs:d.waitNanos()/1e6,deliveryMs:d.deliveryNanos()/1e6,status:String(d.diagnostic().status()),
                        reason:String(d.diagnostic().reason())});
                });
            }
            summary.sparkTps5s=Java.loadClass('me.lucko.spark.api.SparkProvider').get().tps().poll(
                Java.loadClass('me.lucko.spark.api.statistic.StatisticWindow$TicksPerSecond').SECONDS_5);
            return JSON.stringify(summary);
        };
        if(ceeWireFault && ceeWireFault.samples && ['sample-window','apply-wiring','restore-wiring','fault'].indexOf(action)>=0){
            stopSampling();
            var state={owner:samplingOwner,active:true,rows:[],remaining:ceeWireFault.samples};
            var Consumer=Java.loadClass('java.util.function.Consumer');
            state.listener=new Consumer({accept:function(){
                try {
                    var row=JSON.parse(sample());
                    state.rows.push(row);
                } catch(e) {
                    state.rows.push({sampleError:String(e)});
                    state.remaining=1;
                }
                if(--state.remaining===0)stopSampling();
            }});
            ceeWiringSamples=state;
            Java.loadClass('net.neoforged.neoforge.common.NeoForge').EVENT_BUS.addListener(
                Java.loadClass('net.neoforged.bus.api.EventPriority').LOWEST,
                Java.loadClass('net.neoforged.neoforge.event.tick.ServerTickEvent$Post'),state.listener);
            return JSON.stringify({tick:level.getGameTime(),samplingStartNanos:Number(Java.loadClass('java.lang.System').nanoTime()),
                beforeStorage:beforeStorage || null});
        }
        return sample();
    }
    summary.excitationVolts=device(byName.exciter).voltage;
    summary.frequencyHz=entity(byName.frequency).electromagnetism$getFrequency();
    summary.phaseOrder=entity(byName.sync).electromagnetism$isValidConnection();
    summary.wiper=device(byName.divider).progress;
    summary.meterKwh=entity(byName.meter).totalEnergy;
    summary.readings={};
    items.forEach(function(i){
        if(!i.pins || i.name==='brush')return;
        var role=({exciter:'source/dc',transformer:'secondary-voltage',
            cell:'cell/0/copper',sync:'sync/0',zener:'junction',d1:'junction',d2:'junction',d3:'junction',
            d4:'junction',flyback:'junction'})[i.name] || 'main';
        if(i.name==='fixture')role='bulb/'+device(i).nativeBulbIdentity();
        summary.readings[i.name]=reading(i.name,role);
    });
    if(action==='benchmark'){
        var progress=data.ticker.electromagnetism$nativeProgress();
        var domains=[];
        if(progress.isPresent()){summary.captureMs=progress.get().captureNanos()/1e6;summary.captureToDeliveryMs=progress.get().captureToDeliveryNanos()/1e6;}
        if(progress.isPresent())progress.get().domains().forEach(function(d){
            domains.push({session:String(d.session()),tick:d.tick(),completed:d.lastCompletedTick(),attempts:d.attemptedTicks(),
                accepted:d.completedTicks(),solveMs:d.lastSolveNanos()/1e6,nativeMs:d.nativeNanos()/1e6,queueMs:d.queueNanos()/1e6,waitMs:d.waitNanos()/1e6,deliveryMs:d.deliveryNanos()/1e6,status:String(d.diagnostic().status()),
                reason:String(d.diagnostic().reason())});
        });
        var rotor=entity(byName.rotor), source=summary.readings.exciter;
        summary.rotorStressSU=rotor.calculateStressApplied()*Math.abs(rotor.getTheoreticalSpeed());
        summary.domains=domains;
        var fresh=source && [source,summary.readings.transformer,summary.readings.dcMeter].every(function(r){
            return r && r.to>r.from && Math.abs(r.to-source.to)<1e-9;
        }) && domains.some(function(d){
            return d.completed===d.tick && d.status==='READY' && d.tick<=summary.tick &&
                d.tick>=summary.tick-1 && Math.abs(source.to-(d.tick+1)*0.05)<1e-9;
        });
        summary.passed=!!(!missing.length && fresh && summary.rpm===128 && summary.excitationVolts===60 &&
            Math.abs(source.meanV-60)<1e-5 && summary.rotorStressSU>0);
    }
    return JSON.stringify(summary);
})();

"""


def run_scene(action, origin, port=25585, scenario="plant", fault=None):
    code = f"var ceeSceneAction = {json.dumps(action)};\n"
    code += f"var ceeWireFault = {json.dumps(fault)};\n"
    code += f"var ceeScenario = {json.dumps(scenario)};\n"
    # AutoJS retains server-side globals between evaluations. Reset the origin on every call.
    code += f"var ceeSceneOrigin = {json.dumps(origin) if origin is not None else 'undefined'};\n"
    script = ("JSON.stringify(ceeWiringSamples.rows.shift() || null)" if action == "next-sample"
              else code + SCENE)
    timeout_ms = 180000 if scenario in ("full-wave","dc-fault-bench") else 20000
    request = Request(
        f"http://127.0.0.1:{port}/mcp",
        data=json.dumps({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "eval_js", "arguments": {
                "side": "server", "code": script, "timeout_ms": timeout_ms,
            }},
        }).encode("utf-8"),
        headers={"Content-Type": "application/json"},
    )
    deadline = time.monotonic() + 180
    while True:
        with urlopen(request, timeout=timeout_ms/1000+10) as response:
            rpc = json.load(response)
        if "error" in rpc:
            raise RuntimeError(rpc["error"])
        result = rpc["result"]
        payload = result["content"][0]["text"]
        if result.get("isError") and not payload.lstrip().startswith("{"):
            raise RuntimeError(payload)
        evaluation = json.loads(payload)
        if not result.get("isError") and evaluation.get("ok"):
            return json.loads(evaluation["value"])
        reason = str(evaluation.get("error", evaluation))
        if (scenario != "plant" or action not in ("inspect", "observe", "benchmark") or
                "waiting for the server thread" not in reason or time.monotonic() >= deadline):
            raise RuntimeError(reason)
        print(f"Waiting for the server to finish its current tick ({action})...", flush=True)


def benchmark_rectifier(run, scenario, min_tps, max_solve_ms):
    from cee_wiring_faults import valid_junction_heat
    shorted = scenario == "half-wave-short"
    result = {"scenario": scenario, "passed": False, "samples": [],
              "limits": {"minEffectiveTps": min_tps, "maxSolveMs": max_solve_ms}}
    opens_wire = scenario in ("full-wave-phase-open", "full-wave-load-open")
    restore_wire = False
    owns_drive = False

    # At 256 rpm the mixed bridge exceeds reverse withstand before switching.
    # Hold speed constant through baseline, short and isolation.
    rpm = 32 if shorted else 256

    def valid_window(reading, tick, boundary=None):
        fields = ("from", "to", "endV", "meanV", "rmsV", "rmsA", "watts", "absorbedJ")
        return (reading is not None
                and all(isinstance(reading.get(k), (int, float)) and math.isfinite(reading[k]) for k in fields)
                and (abs((reading["to"] - reading["from"]) - 0.05) <= 1e-8 if boundary is None
                     else abs(reading["from"] - boundary) <= 1e-8)
                and abs(reading["to"] - tick * 0.05) <= (1e-8 if shorted else 0.051))

    def measure(stage, first_tick, duration, start=None, sampling_start_ns=None):
        start = time.monotonic() if start is None else start
        last_tick = first_tick
        conducting = set()
        legs = {side + phase for side in (["low"] if shorted else ["low", "high"]) for phase in "ABC"}
        fault = opens_wire and stage == "fault"
        expected_missing = [before["liveFaultWire"]] if fault else []
        open_load = fault and scenario == "full-wave-load-open"
        open_phase = fault and scenario == "full-wave-phase-open"
        expected_legs = set() if open_load else legs - ({"lowA", "highA"} if open_phase else set())
        solve_times, tps_samples = [], []
        measured = 0
        damaged = set()
        switched = shorted and stage == "fault"
        last_damage = None
        while last_tick - first_tick < duration or (not switched and measured < 3):
            scene = run("next-sample" if switched else "benchmark")
            if switched and scene is None and time.monotonic() - start < 20:
                time.sleep(0.02)
                continue
            if not scene or "sampleError" in scene:
                raise RuntimeError(f"{stage}: missing tick sample {scene}")
            if switched and scene["tick"] != last_tick + 1:
                raise RuntimeError(f"{stage}: discontinuous tick samples after {last_tick}")
            elapsed = time.monotonic() - start
            if elapsed > 20:
                result["lastObservation"] = scene
                raise RuntimeError(f"{stage}: tick sampling exceeded 20 seconds")
            if scene["tick"] < last_tick:
                raise RuntimeError(f"{stage}: game clock moved backwards")
            if scene["tick"] == last_tick:
                time.sleep(0.05)
                continue
            last_tick = scene["tick"]
            scene["stage"] = stage
            result["samples"].append(scene)
            boundary = None
            if switched:
                for event in scene["events"]:
                    name = event["recipient"]
                    if (name not in legs - damaged or not event["id"] or not event["branch"]
                            or event["action"] != "DAMAGE"
                            or event["outcome"] != "DELIVERED" or event["present"]
                            or event["time"] != event["boundary"]
                            or not (last_tick-1)*.05-1e-8 <= event["time"] <= last_tick*.05+1e-8
                            or not valid_junction_heat(event)):
                        raise RuntimeError(f"Invalid short protection delivery {event}")
                    damaged.add(name)
                    last_damage = last_tick
                    boundary = max(boundary or 0, event["time"])
                if any(all(e.split(".")[0] not in damaged for e in wire) for wire in scene["missing"]):
                    raise RuntimeError(f"Unrelated wire lost at tick {last_tick}")
            if ((not switched and scene["missing"] != expected_missing) or scene["rpm"] != rpm
                    or scene["excitation"] != 4
                    or (shorted and scene["faultClosed"] != (switched and "lowC" not in damaged))):
                raise RuntimeError(f"{stage}: unexpected wiring or rotor speed at tick {last_tick}")
            if not scene["domains"] or scene["status"] != "READY" or any(
                d["status"] != "READY" or d["completed"] != d["tick"] or d["skips"]
                or not isinstance(d["solveMs"], (int, float)) or not 0 <= d["solveMs"] <= max_solve_ms
                for d in scene["domains"]
            ):
                raise RuntimeError(f"{stage}: simulation rejected, skipped or exceeded the solve-time limit at tick {last_tick}")
            solve_times.append(max(d["solveMs"] for d in scene["domains"]))
            spark_tps = scene["sparkTps5s"]
            if not isinstance(spark_tps, (int, float)) or not math.isfinite(spark_tps):
                raise RuntimeError(f"{stage}: missing spark TPS at tick {last_tick}")
            tps_samples.append(spark_tps)
            readings = scene["readings"]
            live = [v for k, v in readings.items() if k not in damaged]
            if (any(readings[k] is not None for k in damaged)
                    or not all(valid_window(r, last_tick, boundary) for r in live)
                    or max(r["to"] for r in live) - min(r["to"] for r in live) > 1e-8
                    or (shorted and any(readings["tx"+p]["rmsV"] <= 0 for p in "ABC"))):
                raise RuntimeError(f"{stage}: invalid, stale or unsynchronized readings at tick {last_tick}")
            # Allow the switching transient to settle before checking the steady fault signature.
            if not opens_wire or last_tick - first_tick >= 5:
                conducting.update(k for k in legs - damaged if readings[k]["rmsA"] > 0.01)
            if last_tick - first_tick >= 5:
                measured += 1
                if not shorted:
                    load = readings["load"]
                    if open_load:
                        if load["rmsA"] > 1e-5 or abs(load["watts"]) > 1e-4:
                            raise RuntimeError(f"{stage}: disconnected load still drew power at tick {last_tick}")
                    else:
                        phases = [readings["tx" + p]["endV"] for p in ("BC" if open_phase else "ABC")]
                        span = max(phases) - min(phases)
                        # A two-phase bridge crosses zero. Compare the instantaneous envelope
                        # there too, but use mean power over the window to verify conduction.
                        if ((not open_phase and span <= 10) or load["watts"] <= 0 or load["meanV"] <= 0
                                or abs(load["endV"] - span) > 4 + 0.05 * span):
                            raise RuntimeError(f"{stage}: DC load did not follow the connected phases at tick {last_tick}")
            if not switched:
                time.sleep(0.05)
        if switched:
            elapsed = (scene["nanoTime"] - sampling_start_ns) / 1e9
            if not last_damage or last_tick - last_damage < 20 or "lowC" not in damaged or not conducting:
                raise RuntimeError("Short did not conduct, isolate and sustain 20 ticks after damage")
            result["damagedLegs"] = sorted(damaged)
            result["ticksAfterDamage"] = last_tick - last_damage
        solve_times.sort()
        stats = {"firstTick": first_tick, "lastTick": last_tick, "samples": len(solve_times),
                 "effectiveTps": (last_tick - first_tick) / elapsed, "minSparkTps5s": min(tps_samples),
                 "p95WorstDomainSolveMs": solve_times[math.ceil(0.95 * len(solve_times)) - 1],
                 "maxDomainSolveMs": solve_times[-1], "conductingLegs": sorted(conducting)}
        result["windows"][stage] = stats
        if stats["effectiveTps"] < min_tps or (not shorted and conducting != expected_legs):
            raise RuntimeError(f"{stage}: insufficient throughput or unexpected conducting legs (expected {sorted(expected_legs)})")
        return stats

    try:
        if run("inspect")["empty"]:
            run("setup")
        deadline = time.monotonic() + 30
        while True:
            try:
                before = run("observe")
                break
            except RuntimeError as error:
                if "Terminal unavailable" not in str(error) or time.monotonic() >= deadline:
                    raise
                time.sleep(0.1)
        result["origin"] = before["origin"]
        owns_drive = True
        run("stop")
        if before["missing"]:
            deadline = time.monotonic() + 10
            while run("observe")["rpm"] != 0:
                if time.monotonic() >= deadline:
                    raise RuntimeError("Drive did not stop before wiring")
                time.sleep(0.05)
            run("connect")
        started = run("start")
        deadline = time.monotonic() + 15
        while True:
            ready = run("observe")
            if ready["tick"] > started["tick"] and ready["rpm"] == rpm and ready["excitation"] == 4:
                break
            if time.monotonic() >= deadline:
                raise RuntimeError(f"Four-stator alternator did not reach {rpm} rpm")
            time.sleep(0.05)

        result["beforeLoad"] = ready
        result["windows"] = {}
        if opens_wire or shorted:
            measure("baseline", ready["tick"], 20)
            restore_wire = opens_wire
        switching = shorted or opens_wire
        start = time.monotonic()
        if shorted:
            switch = run("fault", fault={"samples": 100, "remove": [], "add": []})
            active = measure("fault", switch["tick"], 100, start, switch["samplingStartNanos"])
        else:
            first_tick = run("fault")["tick"] if switching else ready["tick"]
            active = measure("fault" if switching else "loaded", first_tick, 100, start)
        result["effectiveTps"] = active["effectiveTps"]
        result["conductingLegs"] = active["conductingLegs"]
        if opens_wire:
            repaired = run("repair")
            restore_wire = False
            measure("recovered", repaired["tick"], 20)
        result["passed"] = True
    except (OSError, ValueError, KeyError, RuntimeError) as error:
        result["error"] = str(error)
    finally:
        if owns_drive:
            try:
                result["stop"] = run("stop")
                if restore_wire and "drive" in result["stop"]["stopped"]:
                    result["restoredWire"] = run("repair")
                if "drive" not in result["stop"]["stopped"]:
                    result["passed"] = False
                    result["stopError"] = "Benchmark drive unavailable at shutdown"
            except (OSError, ValueError, KeyError, RuntimeError) as error:
                result["passed"] = False
                result["stopError"] = str(error)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--action", default="benchmark", choices=(
        "benchmark", "observe", "layout", "setup", "connect", "start", "stop",
        "signal-high", "signal-low", "fault", "repair",
    ))
    parser.add_argument("--origin", type=int, nargs=3, metavar=("X", "Y", "Z"))
    parser.add_argument("--port", type=int, default=25585, help="Local AutoJS port")
    parser.add_argument("--scenario", choices=("plant", "half-wave-short", "full-wave", "full-wave-phase-open", "full-wave-load-open", "wiring-faults"), default="plant")
    parser.add_argument("--wiring-mode", choices=("independent", "continuous"),
                        help="Run one wiring sweep in this world (default: independent, then continuous)")
    parser.add_argument("--wiring-fixture", choices=("dc-fault-bench", "full-wave"),
                        help="Limit a wiring sweep to one fixture")
    parser.add_argument("--wiring-case", help="Run one named fault and its recovery on the matching fixture")
    parser.add_argument("--min-tps", type=float, default=15, help="Minimum measured throughput for rectifier scenarios")
    parser.add_argument("--max-solve-ms", type=float, default=250, help="Maximum sampled domain solve time for rectifier scenarios")
    parser.add_argument("--output", type=Path, help="JSON output path for a benchmark run")
    args = parser.parse_args()
    if (args.wiring_mode or args.wiring_fixture or args.wiring_case) and args.scenario != "wiring-faults":
        parser.error("Wiring fixture and mode options require --scenario wiring-faults")
    if not (0 < args.min_tps <= 20 and 0 < args.max_solve_ms < float("inf")):
        parser.error("Require 0 < min-tps <= 20 and a finite positive max-solve-ms")
    run = partial(run_scene, origin=args.origin, port=args.port, scenario=args.scenario)
    if args.scenario == "wiring-faults":
        if args.action != "benchmark" or args.origin is None:
            parser.error("wiring-faults requires --action benchmark and --origin X Y Z; the DC bench is 16 blocks east")
        from cee_wiring_faults import BRIDGE, DC, run_sweep
        cases = DC if args.wiring_fixture == "dc-fault-bench" else BRIDGE if args.wiring_fixture == "full-wave" else DC | BRIDGE
        if args.wiring_case and args.wiring_case not in cases:
            parser.error("Unknown wiring case for this fixture: " + args.wiring_case)
        def checkpoint(progress):
            args.output.parent.mkdir(parents=True, exist_ok=True)
            temporary = args.output.with_name(args.output.name + ".partial")
            temporary.write_text(json.dumps(dict(progress, passed=False, complete=False)) + "\n", encoding="utf-8")
            temporary.replace(args.output)
        scene = run_sweep(run_scene, args.origin, args.port, args.min_tps, args.max_solve_ms,
                          checkpoint if args.output else None,
                          (args.wiring_mode,) if args.wiring_mode else ("independent", "continuous"),
                          args.wiring_fixture, args.wiring_case)
    elif args.action == "benchmark" and args.scenario != "plant":
        scene = benchmark_rectifier(run, args.scenario, args.min_tps, args.max_solve_ms)
    elif args.action == "benchmark":
        if run("inspect")["empty"]:
            run("setup")
        deadline = time.monotonic() + 30
        while True:
            try:
                before = run("benchmark")
                break
            except RuntimeError as error:
                if "Terminal unavailable" not in str(error) or time.monotonic() >= deadline:
                    raise
                time.sleep(0.2)
        if before["missing"]:
            run("connect")
        scene = before
        if before["rpm"] != 128 or before["excitationVolts"] != 60:
            started = run("start")
            deadline = time.monotonic() + 30
            while True:
                scene = run("benchmark")
                if scene["tick"] > started["tick"] + 1:
                    break
                if time.monotonic() >= deadline:
                    scene["passed"] = False
                    scene["startupWait"] = {"startedTick": started["tick"], "observedTick": scene["tick"]}
                    break
                time.sleep(0.2)
        elif before["missing"]:
            scene = run("benchmark")
    else:
        scene = run(args.action)
    if args.action != "benchmark":
        print(json.dumps(scene, indent=2))
        return 0

    result = json.dumps(scene, indent=2)
    print(result)
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(result + "\n", encoding="utf-8")
    return 0 if scene["passed"] else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, URLError, ValueError, KeyError, IndexError, RuntimeError) as error:
        sys.exit(f"AutoJS run failed: {error}")
