// Origin is the central track block, one block below the first physics bogey.
// Use setup at an empty loaded site, then connect on a later tick to assemble
// the two cars. Use the returned storage positions in cee-three-phase-control.js.
// After reopening the world, secure reinstalls the stand constraints. Pass the
// saved front and rear coupler positions as -ContactOrigin and -ReturnOrigin.
(function () {
    function type(name) { return Java.loadClass(name); }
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
})();


