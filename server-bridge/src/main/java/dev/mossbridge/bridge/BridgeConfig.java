package dev.mossbridge.bridge;

import java.net.URI;
import org.slf4j.Logger;
import com.mojang.logging.LogUtils;

public final class BridgeConfig {
    private static final Logger LOGGER = LogUtils.getLogger();
    private static final String CLI_URL_PROPERTY = "mossbridge.cli.url";
    private static final String FAIL_OPEN_PROPERTY = "mossbridge.fail-open";

    private static final String CLI_URL = normalizeCliUrl(System.getProperty(CLI_URL_PROPERTY));
    private static final boolean FAIL_OPEN = Boolean.parseBoolean(
        System.getProperty(FAIL_OPEN_PROPERTY, "false")
    );

    private BridgeConfig() {
    }

    public static boolean enabled() {
        return CLI_URL != null;
    }

    public static String cliUrl() {
        return CLI_URL;
    }

    public static boolean failOpen() {
        return FAIL_OPEN;
    }

    public static void logStartup() {
        if (CLI_URL == null) {
            LOGGER.warn(
                "Moss Bridge is installed but {} is not set; login bridging is disabled.",
                CLI_URL_PROPERTY
            );
        } else {
            LOGGER.info(
                "Moss Bridge is validating logins through {} (failOpen={}).",
                CLI_URL,
                FAIL_OPEN
            );
        }
    }

    private static String normalizeCliUrl(String raw) {
        if (raw == null || raw.isBlank()) {
            return null;
        }
        try {
            URI uri = URI.create(raw.trim());
            if (!("http".equalsIgnoreCase(uri.getScheme()) || "https".equalsIgnoreCase(uri.getScheme()))
                || uri.getHost() == null
                || uri.getRawUserInfo() != null
                || uri.getRawQuery() != null
                || uri.getRawFragment() != null) {
                return null;
            }
            String value = uri.toString();
            return value.endsWith("/") ? value : value + "/";
        } catch (IllegalArgumentException error) {
            return null;
        }
    }
}
