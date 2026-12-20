package dev.mossbridge.performance.mixin;

import dev.mossbridge.performance.ClientMetrics;
import net.minecraft.client.Options;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfoReturnable;

@Mixin(Options.class)
abstract class DistanceMixin {
    @Inject(method = "getEffectiveRenderDistance", at = @At("RETURN"), cancellable = true)
    private void mossLimitDistance(CallbackInfoReturnable<Integer> result) {
        int cap = ClientMetrics.distanceLimit;
        if (cap < result.getReturnValueI()) result.setReturnValue(cap);
    }
}
