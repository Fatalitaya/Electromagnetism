// Server-side sample used by cee-train-fallback.ps1. The driver moves the train
// using Create controls or a schedule; sampling never changes its speed or fuel.
(function () {
    if (typeof ceeTrainId === 'undefined') throw new Error('Select the assembled Create train with -TrainId');
    var UUID = Java.loadClass('java.util.UUID'), train = Java.loadClass('com.simibubi.create.Create').RAILWAYS.trains.get(UUID.fromString(ceeTrainId));
    if (!train || train.invalid || train.derailed) throw new Error('Expected a valid assembled train on track');
    var level = Java.loadClass('net.neoforged.neoforge.server.ServerLifecycleHooks').getCurrentServer().overworld();
    var fitted = false, present = false;
    train.carriages.forEach(function (car) {
        fitted = fitted || car.electroEnergetics$hasElectricMotor();
        present = present || car.getDimensionalIfPresent(level.dimension()) !== null;
    });
    if (!present) throw new Error('Train must be in the overworld');
    var ticker = Java.loadClass('com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData').load(level).ticker;
    var key = String(train.id) + '/native-train/main';
    var branch = UUID.nameUUIDFromBytes(key.split('').map(function (c) { return c.charCodeAt(0); }));
    var opt = ticker.electromagnetism$reading(branch), r = opt.isPresent() ? opt.get() : null;
    var tick = Number(level.getGameTime());
    var fresh = !!(r && r.windowEnd() > r.windowStart() && Math.abs(r.windowEnd() - tick * 0.05) <= 0.051);
    var config = Java.loadClass('com.simibubi.create.infrastructure.config.AllConfigs').server().trains;
    var fuel = Number(train.fuelTicks);
    return JSON.stringify({train:String(train.id), tick:tick, electricMotor:fitted, fuelTicks:fuel,
        speed:Number(train.speed), targetSpeed:Number(train.targetSpeed), acceleration:train.acceleration(),
        createAcceleration:(fuel > 0 ? config.poweredTrainAcceleration : config.trainAcceleration).getF() / 400,
        fresh:fresh, amps:r ? r.rmsCurrent() : null,
        torque:r && r.torqueNewtonMetres().isPresent() ? r.torqueNewtonMetres().getAsDouble() : null});
})();
