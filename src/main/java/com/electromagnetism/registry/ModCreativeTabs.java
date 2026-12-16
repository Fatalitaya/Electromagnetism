package com.electromagnetism.registry;

import com.electromagnetism.ElectromagnetismMod;
import com.george_vi.electroenergetics.CEEBlocks;
import com.george_vi.electroenergetics.CEECreativeTab;
import com.george_vi.electroenergetics.CEEItems;
import net.minecraft.core.registries.BuiltInRegistries;
import net.minecraft.core.registries.Registries;
import net.minecraft.network.chat.Component;
import net.minecraft.world.item.CreativeModeTab;
import net.minecraft.world.item.CreativeModeTab.TabVisibility;
import net.minecraft.world.item.ItemStack;
import net.minecraft.world.level.ItemLike;
import net.neoforged.bus.api.IEventBus;
import net.neoforged.neoforge.event.BuildCreativeModeTabContentsEvent;
import net.neoforged.neoforge.registries.DeferredHolder;
import net.neoforged.neoforge.registries.DeferredRegister;

import java.util.List;

public final class ModCreativeTabs {
    private static final DeferredRegister<CreativeModeTab> REGISTER =
            DeferredRegister.create(Registries.CREATIVE_MODE_TAB, ElectromagnetismMod.ID);
    public static final DeferredHolder<CreativeModeTab, CreativeModeTab> ACCESSORIES = REGISTER.register("base",
            () -> CreativeModeTab.builder()
                    .title(Component.translatable("itemGroup.electromagnetism"))
                    .withTabsBefore(CEECreativeTab.CREATIVE_TAB.getId())
                    .icon(ModBlocks.LIGHT_FIXTURE::asStack)
                    .displayItems((parameters, output) -> {
                        for (Section section : Section.ACCESSORIES) {
                            for (ItemLike entry : section.entries) {
                                if (available(entry))
                                    output.accept(entry);
                            }
                        }
                    }).build());

    private ModCreativeTabs() {}

    public static void register(IEventBus bus) {
        REGISTER.register(bus);
        bus.addListener(ModCreativeTabs::addToCee);
    }

    private static boolean available(ItemLike entry) {
        return entry != CEEItems.ELECTRUM_WIRE
                || BuiltInRegistries.ITEM.getTagOrEmpty(com.george_vi.electroenergetics.CEETags.ELECTRUM_NUGGET)
                        .iterator().hasNext();
    }

    private static void addToCee(BuildCreativeModeTabContentsEvent event) {
        if (event.getTab() != CEECreativeTab.CREATIVE_TAB.get())
            return;

        for (Section section : Section.ACCESSORIES) {
            for (ItemLike entry : section.entries)
                event.remove(new ItemStack(entry), TabVisibility.PARENT_AND_SEARCH_TABS);
        }

        for (Section section : Section.CEE) {
            for (ItemLike entry : section.entries) {
                if (BuiltInRegistries.ITEM.getKey(entry.asItem()).getNamespace().equals(ElectromagnetismMod.ID))
                    event.accept(entry);
            }
        }

        // The old EM tab exposed these even when CEE's optional AC content was hidden.
        for (ItemLike entry : List.<ItemLike>of(CEEBlocks.THREE_PHASE_ALTERNATOR_BRUSHES,
                CEEBlocks.FREQUENCY_METER, CEEBlocks.SYNCHROSCOPE)) {
            ItemStack stack = new ItemStack(entry);
            if (!event.getParentEntries().contains(stack))
                event.accept(stack, TabVisibility.PARENT_TAB_ONLY);
            if (!event.getSearchEntries().contains(stack))
                event.accept(stack, TabVisibility.SEARCH_TAB_ONLY);
        }
    }

    public enum Section {
        // CEE supplies the rest of the equipment, including conditional and addon entries.
        EQUIPMENT(ModBlocks.EXCITATION_STATOR, ModBlocks.AC_MOTOR, ModBlocks.THREE_PHASE_MOTOR,
                ModBlocks.POWER_RESISTOR, ModBlocks.DC_LINK_CAPACITOR, ModBlocks.POWER_CHOKE,
                ModBlocks.HIGH_VOLTAGE_RECTIFIER, ModBlocks.THREE_PHASE_RECTIFIER,
                ModBlocks.REVERSING_SWITCH, ModBlocks.SIGNAL_GENERATOR,
                ModBlocks.RADIO_TRANSMITTER, ModBlocks.RADIO_RECEIVER, ModBlocks.HEATING_COIL),
        COMPONENTS(CEEBlocks.RESISTOR, CEEBlocks.CREATIVE_RESISTOR, CEEBlocks.POTENTIOMETER,
                CEEBlocks.REDSTONE_POTENTIOMETER, CEEBlocks.CAPACITOR, CEEBlocks.INDUCTOR,
                ModBlocks.SIGNAL_RESISTOR, ModBlocks.SIGNAL_CAPACITOR, ModBlocks.SIGNAL_INDUCTOR,
                CEEBlocks.DIODE, ModBlocks.ZENER_DIODE, ModBlocks.DETECTOR_DIODE, ModBlocks.NPN_TRANSISTOR,
                ModBlocks.PNP_TRANSISTOR, ModBlocks.N_MOSFET, ModBlocks.P_MOSFET,
                ModBlocks.MICROPHONE, ModBlocks.ANTENNA, ModBlocks.YAGI_ANTENNA),
        CIRCUIT_BOARDS,

        DECORATIONS(CEEBlocks.BULB, ModBlocks.LIGHT_FIXTURE, ModItems.LV_LIGHT_BULB, ModItems.LIGHT_BULB,
                ModItems.GROWTH_LAMP, ModBlocks.FACTORY_LIGHT, ModBlocks.ELECTRIC_BELL, ModBlocks.ICE_BELL,
                ModBlocks.NAILONG_BELL, CEEBlocks.HIGH_VOLTAGE_SIGN, CEEBlocks.ELECTRIC_SHOCK_SIGN, CEEBlocks.GROUNDING_SIGN),
        TOOLS(CEEItems.LINEMANS_STICK, CEEItems.CLAMP_METER, ModItems.DUAL_LEAD_VOLTMETER),
        MATERIALS(CEEItems.TRANSFORMER_CORE_LAMINATION, CEEItems.COMMUTATOR, ModBlocks.CONDUCTIVE_CASING,
                CEEItems.EMPTY_SPOOL, CEEItems.INSULATED_WIRE, CEEItems.HEAVILY_INSULATED_WIRE,
                CEEItems.COPPER_WIRE, CEEItems.ELECTRUM_WIRE, CEEItems.IRON_WIRE, CEEItems.IRON_WIRE_STRAND,
                CEEItems.GLASS_INSULATOR_SEGMENT);

        public static final List<Section> CEE = List.of(EQUIPMENT, COMPONENTS, CIRCUIT_BOARDS);
        public static final List<Section> ACCESSORIES = List.of(DECORATIONS, TOOLS, MATERIALS);
        public final List<ItemLike> entries;

        Section(ItemLike... entries) {
            this.entries = List.of(entries);
        }
    }
}
