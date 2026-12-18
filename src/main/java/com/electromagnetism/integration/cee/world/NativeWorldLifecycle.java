package com.electromagnetism.integration.cee.world;

import com.electromagnetism.integration.cee.CeeSimulationAccess;
import com.george_vi.electroenergetics.simulation.infrastructure.InfrastructureSavedData;
import net.minecraft.server.level.ServerLevel;
import net.neoforged.bus.api.SubscribeEvent;
import net.neoforged.fml.common.EventBusSubscriber;
import net.neoforged.neoforge.event.level.LevelEvent;
import net.neoforged.neoforge.event.server.ServerStoppingEvent;
@EventBusSubscriber(modid="electromagnetism")
public final class NativeWorldLifecycle {
    private NativeWorldLifecycle() {}
    @SubscribeEvent public static void loadedChunk(net.neoforged.neoforge.event.level.ChunkEvent.Load event) {
        if(event.getLevel() instanceof ServerLevel level) CircuitChanges.chunkChanged(level,event.getChunk().getPos().toLong());
    }
    @SubscribeEvent public static void unloadedChunk(net.neoforged.neoforge.event.level.ChunkEvent.Unload event) {
        if(event.getLevel() instanceof ServerLevel level) CircuitChanges.chunkChanged(level,event.getChunk().getPos().toLong());
    }
    private static boolean catalogReady;

    public static synchronized void initializeCatalog() {
        if (catalogReady) return;
        long start = System.nanoTime();
        try {
            com.electromagnetism.simulation.NativeLinearBridge.loadPackaged();
            com.electromagnetism.simulation.NativeLinearBridge.initializeCatalog();
            catalogReady = true;
            com.mojang.logging.LogUtils.getLogger().info("Native electrical catalog ready in {} us",
                    (System.nanoTime() - start) / 1000);
        } catch (java.io.IOException | LinkageError | RuntimeException unavailable) {
            com.mojang.logging.LogUtils.getLogger().warn("Unable to initialize native model catalog", unavailable);
        }
    }
    @SubscribeEvent public static void starting(net.neoforged.neoforge.event.server.ServerStartingEvent event) {
        initializeCatalog();
        for (ServerLevel level : event.getServer().getAllLevels()) prepare(level);
    }

    @SubscribeEvent public static void loaded(LevelEvent.Load event) {
        if (event.getLevel() instanceof ServerLevel level && level.getServer().isSameThread()
                && level.getServer().isReady()) prepare(level);
    }

    private static void prepare(ServerLevel level) {
        ((CeeSimulationAccess) InfrastructureSavedData.load(level).ticker).electromagnetism$prepareNative();
    }

    @SubscribeEvent public static void stopping(ServerStoppingEvent event) {
        for(ServerLevel level:event.getServer().getAllLevels()) close(level);
    }
    @SubscribeEvent public static void unloading(LevelEvent.Unload event) {
        if(event.getLevel() instanceof ServerLevel level) close(level);
    }
    private static void close(ServerLevel level) {
        ((CeeSimulationAccess)InfrastructureSavedData.load(level).ticker).electromagnetism$closeNative();
    }
}
