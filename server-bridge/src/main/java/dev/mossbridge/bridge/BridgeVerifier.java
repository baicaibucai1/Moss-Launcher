package dev.mossbridge.bridge;

import com.google.gson.JsonObject;
import com.google.gson.JsonParser;
import com.mojang.authlib.GameProfile;
import java.io.InputStream;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.UUID;
import net.minecraft.util.StringUtil;
import org.slf4j.Logger;
import com.mojang.logging.LogUtils;

public final class BridgeVerifier {
    private static final Logger LOGGER = LogUtils.getLogger();
    private static final Duration CONNECT_TIMEOUT = Duration.ofSeconds(3);
    private static final Duration REQUEST_TIMEOUT = Duration.ofSeconds(4);
    private static final int MAX_RESPONSE_BYTES = 64 * 1024;
    private static final HttpClient CLIENT = HttpClient.newBuilder()
        .connectTimeout(CONNECT_TIMEOUT)
        .build();

    private BridgeVerifier() {
    }

    public static Resolution resolve(String playerName, UUID profileId) {
        if (!BridgeConfig.enabled()) {
            return Resolution.skip();
        }
        if (!StringUtil.isValidPlayerName(playerName)) {
            return Resolution.failure("Invalid Moss player name.");
        }
        try {
            boolean mossbridgeProof = profileId.version() == 8;
            JsonObject body = new JsonObject();
            body.addProperty("playerName", playerName);
            if (mossbridgeProof) {
                body.addProperty("deviceProof", profileId.toString());
            }

            URI endpoint = URI.create(BridgeConfig.cliUrl() + "v1/session/verify");
            HttpRequest request = HttpRequest.newBuilder(endpoint)
                .timeout(REQUEST_TIMEOUT)
                .header("content-type", "application/json")
                .POST(HttpRequest.BodyPublishers.ofString(body.toString()))
                .build();
            HttpResponse<InputStream> response = CLIENT.send(
                request,
                HttpResponse.BodyHandlers.ofInputStream()
            );
            if (response.statusCode() < 200 || response.statusCode() >= 300) {
                response.body().close();
                return failureOrOpen("Moss CLI rejected login with HTTP " + response.statusCode(), null);
            }
            String responseBody;
            try (InputStream stream = response.body()) {
                byte[] bytes = stream.readNBytes(MAX_RESPONSE_BYTES + 1);
                if (bytes.length > MAX_RESPONSE_BYTES) {
                return failureOrOpen("Moss CLI response is too large.", null);
                }
                responseBody = new String(bytes, StandardCharsets.UTF_8);
            }

            JsonObject result = JsonParser.parseString(responseBody).getAsJsonObject();
            if (!result.has("allowed") || !result.get("allowed").getAsBoolean()) {
                String reason = result.has("reason")
                    ? result.get("reason").getAsString()
                    : "server rejected the login";
                return failureOrOpen("Moss login denied: " + reason, null);
            }

            JsonObject account = result.has("account") && result.get("account").isJsonObject()
                ? result.getAsJsonObject("account")
                : null;
            if (account == null) {
                return Resolution.skip();
            }

            String stableName = account.get("playerName").getAsString();
            if (!stableName.equalsIgnoreCase(playerName)) {
                return failureOrOpen("Moss account name does not match the login name.", null);
            }
            UUID stableUuid = UUID.fromString(account.get("playerUuid").getAsString());
            return Resolution.handled(new GameProfile(stableUuid, stableName));
        } catch (InterruptedException error) {
            Thread.currentThread().interrupt();
            return failureOrOpen("Moss CLI verification was interrupted.", error);
        } catch (Exception error) {
            return failureOrOpen("Moss CLI verification failed.", error);
        }
    }

    private static Resolution failureOrOpen(String message, Throwable error) {
        if (BridgeConfig.failOpen()) {
            if (error == null) {
                LOGGER.warn("{}, falling back to vanilla offline login.", message);
            } else {
                LOGGER.warn("{}, falling back to vanilla offline login.", message, error);
            }
            return Resolution.skip();
        }
        if (error == null) {
            LOGGER.warn(message);
        } else {
            LOGGER.warn(message, error);
        }
        return Resolution.failure(message);
    }

    public record Resolution(boolean handled, GameProfile profile, String error) {
        public static Resolution skip() {
            return new Resolution(false, null, null);
        }

        public static Resolution handled(GameProfile profile) {
            return new Resolution(true, profile, null);
        }

        public static Resolution failure(String message) {
            return new Resolution(true, null, message);
        }
    }
}
