/**
 * Public exports of the `@harmusai/harmus` package: the CoreBridge and
 * the plugin loader, for hosts that embed the CLI in their own apps.
 */

export { CoreBridge } from "./core-bridge.ts";
export type {
        CoreEvent,
        ExternalToolSpec,
        ExternalToolExecutor,
        ApprovalRequest,
        ApprovalHandler,
} from "./core-bridge.ts";
export {
        discoverPlugins,
        discoverPluginReport,
        validatePlugin,
        loadPluginSettings,
        savePluginSettings,
        pluginSettingsPath,
        BUILTIN_TOOL_NAMES,
        DEFAULT_PERMISSIONS,
} from "./plugins/loader.ts";
export type {
        LoadedPlugin,
        PluginValidation,
        PluginIssue,
        PluginReport,
        PluginSettings,
} from "./plugins/loader.ts";
export { activate, bindToBridge } from "./plugins/runtime.ts";
export const VERSION = "0.4.0";
