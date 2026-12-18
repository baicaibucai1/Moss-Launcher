package dev.mossbridge.bridge.mixin;

import com.mojang.authlib.GameProfile;
import dev.mossbridge.bridge.BridgeConfig;
import dev.mossbridge.bridge.BridgeVerifier;
import net.minecraft.network.Connection;
import net.minecraft.network.chat.Component;
import net.minecraft.network.protocol.login.ServerboundHelloPacket;
import net.minecraft.server.MinecraftServer;
import net.minecraft.server.network.ServerLoginPacketListenerImpl;
import net.minecraft.util.StringUtil;
import org.spongepowered.asm.mixin.Final;
import org.spongepowered.asm.mixin.Mixin;
import org.spongepowered.asm.mixin.Shadow;
import org.spongepowered.asm.mixin.injection.At;
import org.spongepowered.asm.mixin.injection.Inject;
import org.spongepowered.asm.mixin.injection.callback.CallbackInfo;

@Mixin(ServerLoginPacketListenerImpl.class)
public abstract class ServerLoginPacketListenerMixin {
    @Shadow
    @Final
    MinecraftServer server;

    @Shadow
    @Final
    Connection connection;

    @Shadow
    abstract void startClientVerification(GameProfile profile);

    // Resolve the account before publishing VERIFYING to the server tick thread.
    // At TAIL the server could already have sent the offline profile to the client.
    @Inject(
        method = "handleHello",
        at = @At(value = "INVOKE", target = "Lnet/minecraft/core/UUIDUtil;createOfflineProfile(Ljava/lang/String;)Lcom/mojang/authlib/GameProfile;"),
        cancellable = true
    )
    private void mossbridge$handleHello(ServerboundHelloPacket packet, CallbackInfo callback) {
        if (!BridgeConfig.enabled()
            || this.server.usesAuthentication()
            || this.connection.isMemoryConnection()
            || !StringUtil.isValidPlayerName(packet.name())) {
            return;
        }

        BridgeVerifier.Resolution resolution = BridgeVerifier.resolve(
            packet.name(),
            packet.profileId()
        );
        if (!resolution.handled()) {
            return;
        }

        callback.cancel();
        ServerLoginPacketListenerImpl listener = (ServerLoginPacketListenerImpl) (Object) this;
        if (resolution.error() != null) {
            listener.disconnect(Component.literal(resolution.error()));
            return;
        }

        this.startClientVerification(resolution.profile());
    }
}
