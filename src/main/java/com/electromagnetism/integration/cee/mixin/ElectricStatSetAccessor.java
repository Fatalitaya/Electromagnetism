package com.electromagnetism.integration.cee.mixin;

import com.george_vi.electroenergetics.client.ElectricStatsTooltipModifier.ElectricStatEntry;
import com.george_vi.electroenergetics.client.ElectricStatsTooltipModifier.ElectricStatSet;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.gen.Accessor;

import java.util.List;

@Mixin(value = ElectricStatSet.class, remap = false)
public interface ElectricStatSetAccessor {
    @Accessor("entries")
    List<ElectricStatEntry> electromagnetism$entries();
}
