import { definePlugin, defineTool, defineCommand, textOutput } from "@fumaly/harmus-plugin-sdk";

/**
 * word-count — an example Harmus plugin.
 *
 * Demonstrates every plugin capability:
 *  - a tool the model can call (`word_count`)
 *  - a command you can run (`harmus plugins run word-count -- "some text"`)
 *  - event observation (logs tool activity lines prefixed with [word-count])
 *  - setup lifecycle
 */

const wordCount = defineTool({
	name: "word_count",
	description: "Count words, lines, and characters in text. Use when the user asks for text statistics.",
	inputSchema: {
		type: "object",
		properties: {
			text: { type: "string", description: "The text to analyze" },
		},
		required: ["text"],
	},
	execute(input) {
		const text = String(input.text ?? "");
		const words = text.trim() ? text.trim().split(/\s+/).length : 0;
		const lines = text ? text.split("\n").length : 0;
		return textOutput(
			JSON.stringify({ words, lines, characters: text.length }, null, 2),
		);
	},
});

export default definePlugin({
	name: "word-count",
	version: "0.1.0",
	description: "Counts words, lines, and characters — as a model tool and as a user command.",
	async setup(ctx) {
		ctx.log(`ready (loaded from ${ctx.pluginDir})`);
	},
	tools: [wordCount],
	commands: [
		defineCommand({
			name: "word-count",
			description: "Count words in text: harmus plugins run word-count -- <text>",
			async run(argv, ctx) {
				const text = argv.join(" ");
				if (!text) {
					ctx.stdout("usage: harmus plugins run word-count -- <text>");
					return 2;
				}
				const words = text.trim().split(/\s+/).length;
				ctx.stdout(`${words} word(s), ${text.length} character(s)`);
				return 0;
			},
		}),
	],
	onEvent(event, ctx) {
		if (event.type === "tool_end" && !event.error) {
			ctx.log(`tool ${event.name} finished`);
		}
	},
});
