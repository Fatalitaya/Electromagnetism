package com.electromagnetism.client;

import com.electromagnetism.config.ModConfigs;
import com.electromagnetism.content.electronics.ComponentRatings;
import com.electromagnetism.content.electronics.RatedPassiveBlock;
import com.electromagnetism.content.lighting.bulb.LightBulbItem;
import com.electromagnetism.integration.cee.mixin.ElectricStatSetAccessor;
import com.electromagnetism.registry.ModBlocks;
import com.electromagnetism.registry.ModItems;
import com.george_vi.electroenergetics.CEEBlocks;
import com.george_vi.electroenergetics.client.ElectricStatsTooltipModifier;
import com.george_vi.electroenergetics.client.ElectricStatsTooltipModifier.ElectricStatEntry;
import com.george_vi.electroenergetics.client.ElectricStatsTooltipModifier.ElectricStatSet;
import com.george_vi.electroenergetics.foundation.CEELang;
import com.simibubi.create.foundation.item.TooltipModifier;
import net.minecraft.ChatFormatting;
import net.minecraft.world.item.Item;
import net.minecraft.world.item.BlockItem;
import net.neoforged.fml.event.lifecycle.FMLClientSetupEvent;

import static com.electromagnetism.content.electronics.ComponentRatings.*;
import static com.george_vi.electroenergetics.client.ElectricStatsTooltipModifier.ALL_ENTRIES;
import static com.george_vi.electroenergetics.client.ElectricStatsTooltipModifier.ElectricStatType.*;

public final class ComponentRatingTooltip {
    public static TooltipModifier create(Item item) {
        var stats = new ElectricStatsTooltipModifier(item);
        if (!(item instanceof BlockItem block) || !(block.getBlock() instanceof RatedPassiveBlock passive)
                || !(passive.rating instanceof Storage storage)) return stats;
        return stats.andThen(event -> {
            var lines = event.getToolTip();
            if (storage instanceof Capacitor capacitor) {
                CEELang.translate("tooltip.electromagnetism.capacitance").style(ChatFormatting.GRAY).addTo(lines);
                CEELang.formatCapacitance(capacitor.farads()).addTo(lines);
                CEELang.translate("tooltip.electromagnetism.esr").style(ChatFormatting.GRAY).addTo(lines);
            } else if (storage instanceof Inductor inductor) {
                CEELang.translate("tooltip.electromagnetism.inductance").style(ChatFormatting.GRAY).addTo(lines);
                CEELang.formatInductance(inductor.henries()).addTo(lines);
                CEELang.translate("tooltip.electromagnetism.winding_resistance").style(ChatFormatting.GRAY).addTo(lines);
            }
            CEELang.formatResistance(storage.loss().ohms()).addTo(lines);
        });
    }

    public static void register(FMLClientSetupEvent event) {
        event.enqueueWork(() -> {
            ALL_ENTRIES.register(CEEBlocks.ALTERNATOR_BRUSHES.asItem(), brushes());
            ALL_ENTRIES.register(CEEBlocks.THREE_PHASE_ALTERNATOR_BRUSHES.asItem(), brushes());
            ALL_ENTRIES.register(CEEBlocks.DIODE.asItem(), rectifier(DIODE));
            ALL_ENTRIES.register(ModBlocks.HIGH_VOLTAGE_RECTIFIER.asItem(), rectifier(HIGH_VOLTAGE_RECTIFIER));
            ALL_ENTRIES.register(ModBlocks.THREE_PHASE_RECTIFIER.asItem(), rectifier(HIGH_VOLTAGE_RECTIFIER));
            ALL_ENTRIES.register(ModBlocks.DETECTOR_DIODE.asItem(), new ElectricStatSet()
                    .addMaxCurrent(() -> DETECTOR_AMPERES));
            ALL_ENTRIES.register(ModBlocks.ZENER_DIODE.asItem(), new ElectricStatSet()
                    .add(new ElectricStatEntry(VOLTAGE, "electromagnetism.zener_voltage", () -> ZENER_VOLTS))
                    .addMaxPower(() -> ZENER_CONTINUOUS_WATTS));
            for (var entry : java.util.List.of(ModBlocks.POWER_RESISTOR, ModBlocks.DC_LINK_CAPACITOR,
                    ModBlocks.POWER_CHOKE, ModBlocks.SIGNAL_RESISTOR, ModBlocks.SIGNAL_CAPACITOR, ModBlocks.SIGNAL_INDUCTOR)) {
                var stats = new ElectricStatSet();
                switch (entry.get().rating) {
                    case Resistor r -> stats.addResistance(r::ohms).addMaxPower(r::continuousWatts);
                    case Storage s -> {
                        stats.addMaxVoltage(s::insulationVolts);
                        if (s instanceof Capacitor)
                            stats.add(new ElectricStatEntry(MAX_CURRENT, "electromagnetism.ripple_current", s.loss()::rmsAmperes));
                        else
                            stats.addMaxCurrent(s.loss()::rmsAmperes);
                    }
                }
                ALL_ENTRIES.register(entry.asItem(), stats);
            }
            // CEE already registers its bulb with a fixed resistance and voltage.
            var bulb = ALL_ENTRIES.get(CEEBlocks.BULB.asItem());
            ((ElectricStatSetAccessor) bulb).electromagnetism$entries()
                    .removeIf(entry -> entry.statType() == RESISTANCE || entry.statType() == VOLTAGE);
            bulb.addVoltage(() -> 220).addPower(() -> ModConfigs.server().ceeBulbWatts.getF());
            ALL_ENTRIES.register(CEEBlocks.RESISTIVE_HEATER.asItem(), new ElectricStatSet()
                    .addVoltage(() -> 220).addPower(() -> ModConfigs.server().ceeHeaterWatts.getF()));
            ALL_ENTRIES.register(CEEBlocks.ELECTRIC_PUMP.asItem(), new ElectricStatSet()
                    .addPower(() -> ModConfigs.server().pumpInputWatts()));
            ALL_ENTRIES.register(ModBlocks.HEATING_COIL.asItem(), new ElectricStatSet()
                    .addVoltage(() -> Math.sqrt((double) ModConfigs.server().coilRatedWatts.getF()
                            * ModConfigs.server().coilResistanceOhms.getF()))
                    .addPower(() -> ModConfigs.server().coilRatedWatts.getF()));
            registerBulb(ModItems.LV_LIGHT_BULB.get());
            registerBulb(ModItems.LIGHT_BULB.get());
            registerBulb(ModItems.GROWTH_LAMP.get());
        });
    }

    private static ElectricStatSet brushes() {
        return new ElectricStatSet()
                .add(new ElectricStatEntry(MAX_CURRENT, "electromagnetism.phase_current", () -> Math.sqrt(100.0 / ModConfigs.server().generatorRotorOhms.getF())));
    }

    private static ElectricStatSet rectifier(ComponentRatings.Rectifier rating) {
        return new ElectricStatSet()
                .add(new ElectricStatEntry(VOLTAGE, "electromagnetism.peak_reverse", rating::peakReverseVolts))
                .addMaxCurrent(rating::continuousForwardAmperes);
    }

    private static void registerBulb(LightBulbItem bulb) {
        var rating = bulb.thermalProperties();
        ALL_ENTRIES.register(bulb, new ElectricStatSet()
                .addVoltage(rating::ratedVoltage)
                .addPower(rating::ratedPower));
    }
}
