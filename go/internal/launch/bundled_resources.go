package launch

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
)

// Layout holds the resolved binary, writable data, static UI, and optional
// read-only bundle resource directories for a launch invocation.
type Layout struct {
	BinDir     string
	DataRoot   string
	StaticDir  string
	BundleRoot string
}

// ResolveLayout resolves directories for both flat layouts (<bin>/static) and
// packaged zero-Python bundles (<bundle>/bin/deepseek-launch alongside
// <bundle>/static, <bundle>/skills, and <bundle>/evals). Explicit environment
// overrides always take precedence.
func ResolveLayout(executablePath string, lookup func(string) string) (Layout, error) {
	binDir := strings.TrimSpace(lookup("DEEPSEEK_NATIVE_BIN"))
	if binDir == "" {
		if strings.TrimSpace(executablePath) == "" {
			return Layout{}, errors.New("native binary directory is required")
		}
		binDir = filepath.Dir(executablePath)
	}
	envData := strings.TrimSpace(lookup("DEEPSEEK_INFRA_ROOT"))
	envStatic := strings.TrimSpace(lookup("DEEPSEEK_INFRA_STATIC_DIR"))
	envBundle := lookup("DEEPSEEK_INFRA_BUNDLE_ROOT")

	flatHasUI := hasBuiltStaticUI(binDir)
	binAbs, absErr := filepath.Abs(binDir)
	parent := ""
	parentHasUI := false
	if absErr == nil {
		parent = filepath.Dir(binAbs)
		parentHasUI = !flatHasUI && parent != binAbs && hasBuiltStaticUI(parent)
	}

	dataRoot := envData
	if dataRoot == "" {
		if parentHasUI {
			dataRoot = filepath.Join(parent, "data")
		} else {
			dataRoot = filepath.Join(binDir, "data")
		}
	}

	staticDir := envStatic
	if staticDir == "" {
		if parentHasUI {
			staticDir = filepath.Join(parent, "static")
		} else {
			staticDir = filepath.Join(binDir, "static")
		}
	}

	bundleRoot := envBundle
	if strings.TrimSpace(bundleRoot) == "" && envStatic == "" {
		candidate := ""
		if parentHasUI {
			candidate = parent
		} else if flatHasUI && absErr == nil {
			candidate = binAbs
		}
		if candidate != "" && hasBundledSkillCatalog(candidate) && validateBundledResourceRoot(candidate) == nil {
			bundleRoot = candidate
		}
	}

	return Layout{
		BinDir:     binDir,
		DataRoot:   dataRoot,
		StaticDir:  staticDir,
		BundleRoot: bundleRoot,
	}, nil
}

func hasBuiltStaticUI(root string) bool {
	info, err := os.Stat(filepath.Join(root, "static", "ui", "index.html"))
	return err == nil && info.Mode().IsRegular()
}

func hasBundledSkillCatalog(root string) bool {
	skillsInfo, err := os.Stat(filepath.Join(root, "skills", "builtin"))
	if err != nil || !skillsInfo.IsDir() {
		return false
	}
	goldenInfo, err := os.Stat(filepath.Join(root, "evals", "golden", "skills", "skill_eval_cases.jsonl"))
	return err == nil && goldenInfo.Mode().IsRegular()
}

// Bundled resources may be installed outside the authoritative workspace. This
// read-only configuration must never create, chmod or admit a data directory.
func validateBundledResourceRoot(root string) error {
	if root == "" {
		return nil
	}
	invalid := errors.New("bundled resource root must be an existing canonical absolute directory")
	if !filepath.IsAbs(root) {
		return invalid
	}
	info, err := os.Lstat(root)
	if err != nil || !info.IsDir() || info.Mode()&os.ModeSymlink != 0 {
		return invalid
	}
	resolved, err := filepath.EvalSymlinks(root)
	if err != nil || !sameManagedPath(resolved, root) {
		return invalid
	}
	return nil
}
