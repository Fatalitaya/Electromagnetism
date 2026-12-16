package com.electromagnetism.integration.cee.mixin;

import com.electromagnetism.client.CeeCreativeSections;
import com.electromagnetism.registry.ModCreativeTabs.Section;
import com.george_vi.electroenergetics.CEECreativeTab;
import net.minecraft.client.gui.GuiGraphics;
import net.minecraft.client.gui.screens.inventory.CreativeModeInventoryScreen;
import net.minecraft.world.item.CreativeModeTab;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.Shadow;
import org.spongepowered.asm.mixin.Unique;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

@Mixin(CreativeModeInventoryScreen.class)
public abstract class CeeCreativeScreenMixin {
    @Shadow private static CreativeModeTab selectedTab;
    @Shadow private float scrollOffs;
    @Unique private final CeeCreativeSections electromagnetism$sections = new CeeCreativeSections();

    @Inject(method = "selectTab", at = @At(value = "INVOKE",
            target = "Lnet/minecraft/client/gui/screens/inventory/CreativeModeInventoryScreen$ItemPickerMenu;scrollTo(F)V"))
    private void electromagnetism$select(CallbackInfo ci) {
        electromagnetism$arrange();
    }

    @Inject(method = "refreshCurrentTabContents", at = @At(value = "INVOKE",
            target = "Lnet/minecraft/client/gui/screens/inventory/CreativeModeInventoryScreen$ItemPickerMenu;getScrollForRowIndex(I)F"))
    private void electromagnetism$refresh(CallbackInfo ci) {
        electromagnetism$arrange();
    }

    @Unique
    private void electromagnetism$arrange() {
        CreativeModeInventoryScreen screen = (CreativeModeInventoryScreen) (Object) this;
        if (selectedTab == CEECreativeTab.CREATIVE_TAB.get())
            electromagnetism$sections.arrange(screen.getMenu().items, Section.CEE);
    }

    @Inject(method = "renderLabels", at = @At("TAIL"))
    private void electromagnetism$renderSections(GuiGraphics graphics, int mouseX, int mouseY, CallbackInfo ci) {
        if (selectedTab == CEECreativeTab.CREATIVE_TAB.get())
            electromagnetism$sections.render(graphics, scrollOffs);
    }
}
