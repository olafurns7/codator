package main

import (
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"testing"
)

func TestParseLaunchArgsConsumesOnlyPrefixOptions(t *testing.T) {
	tests := []struct {
		name    string
		input   []string
		account string
		args    []string
	}{
		{
			name:  "leading native separator without pinned account",
			input: []string{"--", "-m"},
			args:  []string{"--", "-m"},
		},
		{
			name:    "leading native separator with pinned account",
			input:   []string{"--account", "work", "--", "-m"},
			account: "work",
			args:    []string{"--", "-m"},
		},
		{
			name:    "account and all following arguments stay native",
			input:   []string{"--account", "work", "exec", "--account", "native-value", "--", "prompt with spaces"},
			account: "work",
			args:    []string{"exec", "--account", "native-value", "--", "prompt with spaces"},
		},
		{
			name:  "native account option after native separator",
			input: []string{"--", "--account", "native-value", "--", "prompt"},
			args:  []string{"--", "--account", "native-value", "--", "prompt"},
		},
		{
			name:  "account text in native arguments",
			input: []string{"--model", "--account", "native-value", "--", "prompt"},
			args:  []string{"--model", "--account", "native-value", "--", "prompt"},
		},
		{
			name:  "late wrapper-looking option stays native",
			input: []string{"exec", "--account", "work", "--", "prompt"},
			args:  []string{"exec", "--account", "work", "--", "prompt"},
		},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			account, args, err := parseLaunchArgs(test.input)
			if err != nil {
				t.Fatal(err)
			}
			if account != test.account || !reflect.DeepEqual(args, test.args) {
				t.Fatalf("account=%q args=%q", account, args)
			}
		})
	}
	if _, _, err := parseLaunchArgs([]string{"--account", "../unsafe"}); err == nil {
		t.Fatal("accepted an invalid Codator account name in the prefix")
	}
}

func TestParseInvocation(t *testing.T) {
	got, err := parseInvocation([]string{"codex", "--", "-m"})
	if err != nil || got.verb != "launch" || got.provider != "codex" || !reflect.DeepEqual(got.args, []string{"--", "-m"}) {
		t.Fatalf("native leading separator invocation=%+v err=%v", got, err)
	}
	got, err = parseInvocation([]string{"login", "claude", "personal", "--", "auth", "login"})
	if err != nil || got.verb != "login" || got.provider != "claude" || got.account != "personal" || !reflect.DeepEqual(got.args, []string{"auth", "login"}) {
		t.Fatalf("invocation=%+v err=%v", got, err)
	}
	if _, err := parseInvocation([]string{"login", "codex", "../unsafe"}); err == nil {
		t.Fatal("accepted invalid login label")
	}
	if _, err := parseInvocation([]string{"login", "codex", "personal", "--with-api-key"}); err == nil {
		t.Fatal("accepted native login options without separator")
	}
	if got, err := parseInvocation([]string{"doctor", "claude"}); err != nil || got.verb != "doctor" || got.provider != "claude" {
		t.Fatalf("doctor invocation=%+v err=%v", got, err)
	}
	if _, err := parseInvocation([]string{"doctor", "both"}); err == nil {
		t.Fatal("accepted an invalid doctor provider")
	}
}

func TestParseStatusJSONArguments(t *testing.T) {
	for _, test := range []struct {
		args     []string
		provider string
		json     bool
	}{
		{args: []string{"status"}},
		{args: []string{"status", "--json"}, json: true},
		{args: []string{"status", "--json", "codex"}, provider: "codex", json: true},
		{args: []string{"status", "claude", "--json"}, provider: "claude", json: true},
		{args: []string{"status", "codex"}, provider: "codex"},
	} {
		got, err := parseInvocation(test.args)
		if err != nil || got.verb != "status" || got.provider != test.provider || got.jsonOutput != test.json {
			t.Errorf("parseInvocation(%q) = %+v, %v", test.args, got, err)
		}
	}
	for _, args := range [][]string{
		{"status", "--yaml"},
		{"status", "both"},
		{"status", "--json", "--json"},
		{"status", "codex", "claude"},
		{"status", "claude", "--unknown"},
	} {
		if _, err := parseInvocation(args); !errors.Is(err, errUsage) {
			t.Errorf("parseInvocation(%q) error = %v, want errUsage", args, err)
		}
	}
}

func TestClaudeModelHintUsesOnlyUnambiguousNativeModelFlags(t *testing.T) {
	tests := []struct {
		name string
		args []string
		want claudeModelFamily
	}{
		{"Sonnet alias", []string{"--model", "sonnet"}, claudeModelSonnet},
		{"Opus alias", []string{"--model", "opus"}, claudeModelOpus},
		{"Opus 1m alias", []string{"--model", "opus[1m]"}, claudeModelOpus},
		{"Sonnet 1m alias", []string{"--model", "sonnet[1m]"}, claudeModelSonnet},
		{"Fable alias", []string{"--model", "fable"}, claudeModelFable},
		{"Haiku alias", []string{"--model", "haiku"}, claudeModelHaiku},
		{"current Opus full ID", []string{"--model", "claude-opus-5"}, claudeModelOpus},
		{"current Opus 5.5 full ID", []string{"--model", "claude-opus-5-5"}, claudeModelOpus},
		{"current Sonnet full ID", []string{"--model", "claude-sonnet-5"}, claudeModelSonnet},
		{"current Fable full ID", []string{"--model", "claude-fable-5-1"}, claudeModelFable},
		{"current Fable 5.2 full ID", []string{"--model", "claude-fable-5-2"}, claudeModelFable},
		{"older Fable ID is conservative", []string{"--model", "claude-fable-5"}, ""},
		{"other model version is conservative", []string{"--model", "claude-sonnet-4-5"}, ""},
		{"equals model option", []string{"--model=sonnet"}, claudeModelSonnet},
		{"settings value is not a model hint", []string{"--settings", `{"model":"fable"}`, "--model", "sonnet"}, claudeModelSonnet},
		{"option-looking settings value is skipped whole", []string{"--settings", "--model", "--model", "sonnet"}, claudeModelSonnet},
		{"plugin directory value is skipped whole", []string{"--plugin-dir-no-mcp", "--model=fable", "--model", "sonnet"}, claudeModelSonnet},
		{"cwd option value is skipped whole", []string{"--cwd", "--model", "--model=fable"}, claudeModelFable},
		{"stops at delimiter", []string{"--model", "sonnet", "--", "prompt", "-m", "fable"}, claudeModelSonnet},
		{"delimiter tail with model option is ambiguous", []string{"--model", "sonnet", "--", "--model=fable"}, ""},
		{"prompt tail attached agent override clears hint", []string{"--model", "sonnet", "prompt", "--agent=fable-agent"}, ""},
		{"delimiter tail attached agent override clears hint", []string{"--model", "sonnet", "--", "--agent=fable-agent"}, ""},
		{"prompt tail attached fallback override clears hint", []string{"--model", "sonnet", "prompt", "--fallback-model=claude-opus-5"}, ""},
		{"delimiter tail attached resume override clears hint", []string{"--model", "sonnet", "--", "--resume=session-id"}, ""},
		{"prompt tail attached from-pr override clears hint", []string{"--model", "sonnet", "prompt", "--from-pr=123"}, ""},
		{"delimiter tail attached teleport override clears hint", []string{"--model", "sonnet", "--", "--teleport=session-id"}, ""},
		{"prompt model text is not parsed", []string{"-p", "say --model fable"}, ""},
		{"prompt after a model with later model-looking tokens is ambiguous", []string{"--model", "sonnet", "prompt", "--model", "fable"}, ""},
		{"prompt after a model with equals model tail is ambiguous", []string{"--model", "sonnet", "prompt", "--model=fable"}, ""},
		{"model after a positional is implicit to this observer", []string{"exec", "--model", "sonnet"}, ""},
		{"common model-neutral flags use both value forms", []string{"--dangerously-skip-permissions", "--permission-mode", "bypassPermissions", "--effort=high", "--output-format", "json", "--model", "claude-sonnet-5", "-p", "prompt"}, claudeModelSonnet},
		{"common attached values do not consume following options", []string{"--permission-mode=bypassPermissions", "--effort=high", "--output-format=json", "--model", "claude-sonnet-5"}, claudeModelSonnet},
		{"repeated model values are conservative", []string{"--model", "sonnet", "--model", "fable"}, ""},
		{"fallback model is mixed", []string{"--model", "sonnet", "--fallback-model", "fable"}, ""},
		{"agent override is conservative", []string{"--model", "sonnet", "--agent", "fable-agent"}, ""},
		{"agents override is conservative", []string{"--model", "sonnet", "--agents", `{"agent":{}}`}, ""},
		{"resume picker keeps explicit model", []string{"--model", "sonnet", "--resume"}, claudeModelSonnet},
		{"model before resume", []string{"--model", "claude-opus-5-5", "--resume", "session-id", "-p", "x"}, claudeModelOpus},
		{"model after resume", []string{"--resume", "session-id", "--model", "claude-opus-5-5"}, claudeModelOpus},
		{"model before short resume", []string{"--model", "claude-opus-5-5", "-r", "session-id"}, claudeModelOpus},
		{"model after short resume", []string{"-r", "session-id", "--model", "claude-opus-5-5"}, claudeModelOpus},
		{"model before continue", []string{"--model", "claude-opus-5-5", "--continue", "-p", "x"}, claudeModelOpus},
		{"model after continue", []string{"--continue", "--model", "claude-opus-5-5"}, claudeModelOpus},
		{"model before short continue", []string{"--model", "claude-opus-5-5", "-c"}, claudeModelOpus},
		{"model after short continue", []string{"-c", "--model", "claude-opus-5-5"}, claudeModelOpus},
		{"resume still checks later conflicting model", []string{"--model", "opus", "--resume", "session-id", "--model", "fable"}, ""},
		{"continue still checks later conflicting model", []string{"--model", "opus", "--continue", "--model=fable"}, ""},
		{"add-dir before model", []string{"--add-dir", "/tmp/a", "--model", "opus"}, claudeModelOpus},
		{"add-dir after model", []string{"--model", "opus", "--add-dir", "/tmp/a", "-p", "x"}, claudeModelOpus},
		{"variadic add-dir before model", []string{"--add-dir", "/tmp/a", "/tmp/b", "--model", "opus"}, claudeModelOpus},
		{"variadic add-dir after model", []string{"--model", "opus", "--add-dir", "/tmp/a", "/tmp/b", "-p", "x"}, claudeModelOpus},
		{"add-dir as last option", []string{"--model", "opus", "--add-dir", "/tmp/a", "/tmp/b"}, claudeModelOpus},
		{"add-dir stops at delimiter", []string{"--model", "opus", "--add-dir", "/tmp/a", "--", "prompt"}, claudeModelOpus},
		{"add-dir delimiter retains conflicting model guard", []string{"--model", "opus", "--add-dir", "/tmp/a", "--", "--model=fable"}, ""},
		{"add-dir checks later conflicting model", []string{"--model", "opus", "--add-dir", "/tmp/a", "/tmp/b", "--model", "fable"}, ""},
		{"missing add-dir values stay conservative", []string{"--model", "opus", "--add-dir"}, ""},
		{"add-dir option-looking value stays conservative", []string{"--add-dir", "--model", "opus"}, ""},
		{"add-dir delimiter without values stays conservative", []string{"--model", "opus", "--add-dir", "--"}, ""},
		{"resume and add-dir keep explicit model", []string{"--resume", "session-id", "--add-dir", "/tmp/a", "/tmp/b", "--model", "opus"}, claudeModelOpus},
		{"push lane MCP config", []string{"--mcp-config", "servers.json", "--model", "sonnet"}, claudeModelSonnet},
		{"push lane channels", []string{"--model", "opus", "--dangerously-load-development-channels", "server:taskr"}, claudeModelOpus},
		{"push lane Fable", []string{"--mcp-config", "servers.json", "--model", "fable"}, claudeModelFable},
		{"unknown model is conservative", []string{"--model", "future-model"}, ""},
		{"default alias is conservative", []string{"--model", "default"}, ""},
		{"opusplan alias is conservative", []string{"--model", "opusplan"}, ""},
		{"unknown option grammar is conservative", []string{"--future-option", "value", "--model", "sonnet"}, ""},
		{"unverified short spelling is not inferred", []string{"-m", "sonnet"}, ""},
		{"missing model value is conservative", []string{"--model"}, ""},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			if got := claudeModelHint(test.args); got != test.want {
				t.Fatalf("claudeModelHint(%q) = %q, want %q", test.args, got, test.want)
			}
		})
	}
}

func TestClaudeImplicitModelOnlyWithPlainNativeArgs(t *testing.T) {
	for _, test := range []struct {
		args []string
		want claudeModelFamily
	}{
		{nil, claudeModelOpus},
		{[]string{"--dangerously-skip-permissions", "--permission-mode", "bypassPermissions"}, claudeModelOpus},
		{[]string{"--model", "fable"}, claudeModelFable},
		{[]string{"--mcp-config", "servers.json"}, claudeModelOpus},
		{[]string{"--dangerously-load-development-channels", "server:taskr"}, claudeModelOpus},
		{[]string{"--mcp-config", "--model", "fable"}, ""},
		{[]string{"--dangerously-load-development-channels", "--model", "fable"}, ""},
		{[]string{"--model", "opus", "--mcp-config", "--model", "fable"}, ""},
		{[]string{"--mcp-config"}, ""},
		{[]string{"--dangerously-load-development-channels"}, ""},
		{[]string{"--model", "future"}, ""},
		{[]string{"--model", "fable", "--model", "opus"}, ""},
		{[]string{"--settings", `{}`}, ""},
		{[]string{"--cwd", "/tmp"}, ""},
		{[]string{"--setting-sources", "user"}, ""},
		{[]string{"--plugin-dir", "/tmp/plugin"}, ""},
		{[]string{"--fallback-model", "fable"}, ""},
		{[]string{"--agents", `{}`}, ""},
		{[]string{"--resume", "abc"}, ""},
		{[]string{"--resume"}, ""},
		{[]string{"-r", "abc"}, ""},
		{[]string{"--continue"}, ""},
		{[]string{"-c"}, ""},
		{[]string{"resume"}, ""},
		{[]string{"continue"}, ""},
		{[]string{"--add-dir", "/tmp/a", "/tmp/b"}, claudeModelOpus},
		{[]string{"--add-dir", "/tmp/a", "/tmp/b", "--", "prompt"}, claudeModelOpus},
		{[]string{"--add-dir"}, ""},
		{[]string{"--add-dir", "--model", "opus"}, ""},
		{[]string{"--add-dir", "/tmp/a", "--resume", "abc"}, ""},
		{[]string{"--continue", "--add-dir", "/tmp/a"}, ""},
		{[]string{"--future-flag"}, ""},
		{[]string{"prompt", "--model", "fable"}, ""},
		{[]string{"--", "prompt", "--model=fable"}, ""},
	} {
		if got := claudeModelHintWithFallback(test.args, claudeModelOpus); got != test.want {
			t.Errorf("args %q: got %q, want %q", test.args, got, test.want)
		}
	}
}

func TestParseStatusWatchArguments(t *testing.T) {
	for _, args := range [][]string{{"status", "--watch"}, {"status", "--watch", "codex"}, {"status", "claude", "--watch"}} {
		inv, err := parseInvocation(args)
		if err != nil || !inv.watch || inv.jsonOutput {
			t.Fatalf("watch parse %v: %+v %v", args, inv, err)
		}
	}
	for _, args := range [][]string{{"status", "--watch", "--watch"}, {"status", "--watch", "--json"}, {"status", "--json", "--watch"}, {"status", "--watch", "both"}} {
		if _, err := parseInvocation(args); !errors.Is(err, errUsage) {
			t.Fatalf("accepted %v", args)
		}
	}
}

func TestStatusWatchRefreshCombinations(t *testing.T) {
	for _, args := range [][]string{
		{"status", "--refresh", "--json", "claude"}, {"status", "codex", "--json", "--refresh"}, {"status", "--json", "claude", "--refresh"},
	} {
		inv, err := parseInvocation(args)
		if err != nil || !inv.refresh || !inv.jsonOutput || inv.watch {
			t.Fatalf("parse %v: %+v %v", args, inv, err)
		}
	}
	for _, args := range [][]string{
		{"status", "--watch", "--refresh"}, {"status", "--refresh", "--watch"},
		{"status", "--watch", "claude", "--refresh"}, {"status", "--refresh", "codex", "--watch"},
		{"status", "--watch", "--json", "--refresh"}, {"status", "--refresh", "--json", "--watch"},
		{"status", "--refresh", "--refresh"},
	} {
		if _, err := parseInvocation(args); !errors.Is(err, errUsage) {
			t.Fatalf("accepted %v: %v", args, err)
		}
		home := t.TempDir()
		dataHome := filepath.Join(home, "must-not-create")
		code, _, stderr := runCodatorProcess(t, home, dataHome, t.TempDir(), args)
		if code != 2 {
			t.Fatalf("rejection reached terminal/store: %v code=%d stderr=%q", args, code, stderr)
		}
		if _, err := os.Stat(dataHome); !os.IsNotExist(err) {
			t.Fatalf("invalid flags touched store: %v", err)
		}
	}
}

// Argv shapes the kit launchers pass after Codator's own --account prefix.
func TestClaudeModelHintForKitLauncherArgv(t *testing.T) {
	settings := `{"agentPushNotifEnabled":false,"disableBundledSkills":true,"skillOverrides":{"example":"off"}}`
	worker := func(model string, strict, push bool) []string {
		args := []string{"--model", model, "--effort", "medium", "--dangerously-skip-permissions", "--tools", "Bash,Read,Edit,Write,Grep,Glob,ToolSearch,Skill,WebFetch,WebSearch"}
		if strict {
			args = append(args, "--strict-mcp-config")
		} else {
			args = append(args, "--disallowedTools", "mcp__example__create_item", "--disallowedTools", "mcp__example__delete_item")
		}
		args = append(args, "--settings", settings)
		if push {
			args = append(args, "--mcp-config", "/tmp/push.json", "--dangerously-load-development-channels", "server:taskr")
		}
		return args
	}
	lead := []string{"--model", "claude-opus-5-5", "--effort", "high", "--dangerously-skip-permissions", "--settings", settings, "--add-dir", "/tmp/worktree", "--mcp-config", "/tmp/lead.json", "--dangerously-load-development-channels", "server:taskr"}
	hub := []string{"--model", "claude-opus-5-5", "--effort", "high", "--mcp-config", "/tmp/hub.json", "--dangerously-load-development-channels", "server:taskr"}
	for _, test := range []struct {
		name string
		args []string
		want claudeModelFamily
	}{
		{"launch strict", worker("claude-opus-5-5", true, false), claudeModelOpus},
		{"launch strict push", worker("claude-opus-5-5", true, true), claudeModelOpus},
		{"launch rs- Opus lane", worker("claude-opus-5-5", false, false), claudeModelOpus},
		{"launch rs- Fable lane", worker("claude-fable-5-2", false, false), claudeModelFable},
		{"launch research push", worker("claude-opus-5-5", false, true), claudeModelOpus},
		{"launch Fable 5.1", worker("claude-fable-5-1", true, true), claudeModelFable},
		{"launch Fable 5.2", worker("claude-fable-5-2", true, true), claudeModelFable},
		{"launch Haiku", worker("claude-haiku-5-5", true, false), claudeModelHaiku},
		{"launch Sonnet", worker("claude-sonnet-5-5", true, true), claudeModelSonnet},
		{"lead", lead, claudeModelOpus},
		{"lead resume keeps explicit model", append([]string{"--resume", "session-id"}, lead...), claudeModelOpus},
		{"hub prompt", append(append([]string{}, hub...), "--", "--model fable is prompt text"), claudeModelOpus},
		{"hub extra resume keeps explicit model", append(append([]string{}, hub...), "--resume", "session-id", "--", "prompt"), claudeModelOpus},
		{"hub extra model override", append(append([]string{}, hub...), "--model", "fable", "--", "prompt"), ""},
		{"tools empty list", []string{"--tools", "", "--model", "opus"}, claudeModelOpus},
		{"tools empty list last, as the probe passes it", []string{"--model", "opus", "--verbose", "--no-session-persistence", "--tools", ""}, claudeModelOpus},
		{"tools several values", []string{"--tools", "Bash", "Read", "--model", "opus"}, claudeModelOpus},
		{"tools option-looking value", []string{"--tools", "--model", "opus"}, ""},
		{"missing tools value", []string{"--model", "opus", "--tools"}, ""},
		{"tools then later model override", []string{"--model", "opus", "--tools", "Bash", "--model", "fable"}, ""},
		{"disallowedTools several values", []string{"--disallowedTools", "Edit", "Write", "--model", "opus"}, claudeModelOpus},
		{"disallowed-tools several values", []string{"--disallowed-tools", "Edit,Write", "Bash", "--model", "opus"}, claudeModelOpus},
		{"missing disallowedTools value", []string{"--model", "opus", "--disallowedTools"}, ""},
		{"disallowed-tools option-looking value", []string{"--disallowed-tools", "--model", "opus"}, ""},
		{"attached disallowedTools with another value", []string{"--disallowedTools=Edit", "Write", "--model", "opus"}, claudeModelOpus},
		{"attached disallowed-tools", []string{"--model", "opus", "--disallowed-tools=Edit,Write"}, claudeModelOpus},
		{"empty attached disallowedTools value", []string{"--model", "opus", "--disallowedTools="}, ""},
		{"option-looking attached disallowed-tools value", []string{"--model", "opus", "--disallowed-tools=--model"}, ""},
		{"unknown flag stays conservative", append(worker("claude-opus-5-5", true, false), "--future-flag"), ""},
	} {
		t.Run(test.name, func(t *testing.T) {
			if got := claudeModelHint(test.args); got != test.want {
				t.Fatalf("claudeModelHint(%q) = %q, want %q", test.args, got, test.want)
			}
		})
	}
	for _, args := range [][]string{{"--tools", "Bash,Read"}, {"--strict-mcp-config"}, {"--tools", "Bash", "--strict-mcp-config", "--", "prompt"}} {
		if got := claudeModelHintWithFallback(args, claudeModelOpus); got != claudeModelOpus {
			t.Errorf("implicit args %q: got %q, want %q", args, got, claudeModelOpus)
		}
	}
}
