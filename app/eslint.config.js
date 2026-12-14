import js from "@eslint/js";
import globals from "globals";
import reactHooks from "eslint-plugin-react-hooks";
import reactRefresh from "eslint-plugin-react-refresh";
import tseslint from "typescript-eslint";

export default tseslint.config(
  { ignores: ["dist", "dist-mobile", "src-tauri", "node_modules"] },
  {
    extends: [js.configs.recommended, ...tseslint.configs.recommended],
    files: ["**/*.{ts,tsx}"],
    languageOptions: { ecmaVersion: 2022, globals: globals.browser },
    plugins: { "react-hooks": reactHooks, "react-refresh": reactRefresh },
    rules: {
      ...reactHooks.configs.recommended.rules,
      "react-refresh/only-export-components": ["warn", { allowConstantExport: true }],
    },
  },
  {
    // The phone PWA (P12-T4) runs in Safari: nothing from Tauri, and the desktop modules
    // that reach it (api.ts, mock.ts, media.ts) only as types.
    files: ["src/mobile/**/*.{ts,tsx}"],
    // The dev-only mock backend (loaded by a dynamic import in dev builds) is the exception.
    ignores: ["src/mobile/mockBackend.ts"],
    rules: {
      "@typescript-eslint/no-restricted-imports": [
        "error",
        {
          patterns: [
            { group: ["@tauri-apps/*"], message: "The phone app runs in Safari, not Tauri." },
            {
              group: ["../api", "../mock", "../media", "../App", "../settings/*"],
              allowTypeImports: true,
              message: "Desktop modules pull in Tauri: import their types only.",
            },
          ],
        },
      ],
    },
  },
);
