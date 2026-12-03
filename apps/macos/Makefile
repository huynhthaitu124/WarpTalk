# WarpTalk macOS app. Requires macOS 14.2+, Xcode 16.3+ (Swift 6.1 toolchain, needed by LiveKit 2.19.0), `brew install xcodegen`.
PROJECT := WarpTalk.xcodeproj
SCHEME  := WarpTalk
BUILD   := build
APP     := $(BUILD)/Build/Products/Debug/WarpTalk.app
WEB_DIR := ../web
XCB     := xcodebuild -project $(PROJECT) -scheme $(SCHEME) -configuration Debug -destination 'platform=macOS' -derivedDataPath $(BUILD) MACOSX_DEPLOYMENT_TARGET=14.2  # packages (LiveKit) declare 10.15; Xcode 27 SDK needs 13+

.PHONY: core gen build run test clean open web-export bundle run-bundled release update-keys

# Rust copilot-core -> CopilotCore/CopilotCore.xcframework + CopilotCore.swift (UniFFI). Run once before `make gen`/`build`, and after Rust changes.
core:
	../../crates/pipeline/copilot-core/scripts/build-xcframework.sh

gen:
	xcodegen generate

open: gen
	open $(PROJECT)

# Loads the web app from the URL in Settings (default http://localhost:3000, `cd apps/web && npm run dev`).
build: gen
	$(XCB) build

run: build
	open $(APP)

test: gen
	$(XCB) test

# Static export of the Next.js app into apps/web/out (needs `output: 'export'` in apps/web/next.config).
web-export:
	cd $(WEB_DIR) && npm run build

# App with the web app embedded (warptalk://app/, API proxied to the backend URL from Settings). Fails if no export exists.
bundle: gen web-export
	REQUIRE_WEB_BUNDLE=YES $(XCB) build

run-bundled: bundle
	open $(APP)

# Distributable: Release, universal (Apple silicon + Intel), web embedded, signed with a STABLE identity, zipped into
# ../../dist together with a Sparkle appcast.xml (in-app updates, see README "Releasing").
# The stable identity keeps macOS permission grants (Microphone, System Audio Recording...) across updates; ad-hoc
# signing changed the designated requirement on every build. Override: make release SIGN_IDENTITY="<name or SHA-1>".
REL_APP := $(BUILD)/Build/Products/Release/WarpTalk.app
VERSION := $(shell grep -m1 'MARKETING_VERSION' project.yml | sed 's/.*"\(.*\)"/\1/')
BUILD_NUMBER := $(shell grep -m1 'CURRENT_PROJECT_VERSION' project.yml | sed 's/.*"\(.*\)"/\1/')
SIGN_IDENTITY ?= JQQLND92RJ
RELEASE_REPO ?= huynhthaitu124/WarpTalk
RELEASE_TAG ?= e2e-$(VERSION)
DOWNLOAD_URL ?= https://github.com/$(RELEASE_REPO)/releases/download/$(RELEASE_TAG)/WarpTalk-$(VERSION)-macos.zip
SPARKLE_BIN := $(BUILD)/SourcePackages/artifacts/sparkle/Sparkle/bin
release: gen web-export
	@grep -q 'SUPublicEDKey: "[A-Za-z0-9+/=]\{40,\}"' project.yml || { echo "SUPublicEDKey missing in project.yml (make update-keys)"; exit 1; }
	REQUIRE_WEB_BUNDLE=YES xcodebuild -project $(PROJECT) -scheme $(SCHEME) -configuration Release \
	  -destination 'generic/platform=macOS' -derivedDataPath $(BUILD) MACOSX_DEPLOYMENT_TARGET=14.2 \
	  ARCHS="arm64 x86_64" ONLY_ACTIVE_ARCH=NO build
	rm -rf $(BUILD)/dist && mkdir -p $(BUILD)/dist ../../dist
	ditto --norsrc $(REL_APP) $(BUILD)/dist/WarpTalk.app
	codesign --force --deep --timestamp=none --sign "$(SIGN_IDENTITY)" --preserve-metadata=entitlements,flags,runtime $(BUILD)/dist/WarpTalk.app
	codesign -v --strict --deep $(BUILD)/dist/WarpTalk.app
	codesign -d -r- $(BUILD)/dist/WarpTalk.app 2>&1 | grep designated
	lipo -info $(BUILD)/dist/WarpTalk.app/Contents/MacOS/WarpTalk
	rm -f ../../dist/WarpTalk-$(VERSION)-macos.zip
	COPYFILE_DISABLE=1 ditto -c -k --norsrc --keepParent $(BUILD)/dist/WarpTalk.app ../../dist/WarpTalk-$(VERSION)-macos.zip
	SPARKLE_BIN=$(SPARKLE_BIN) RELEASE_NOTES_URL=https://github.com/$(RELEASE_REPO)/releases/tag/$(RELEASE_TAG) \
	  bash Scripts/make-appcast.sh ../../dist/WarpTalk-$(VERSION)-macos.zip $(VERSION) $(BUILD_NUMBER) $(DOWNLOAD_URL) ../../dist/appcast.xml

# One-time: create the Sparkle EdDSA key pair in the login keychain (no-op if it exists) and print the public key
# for SUPublicEDKey in project.yml. Back up the private key: `$(SPARKLE_BIN)/generate_keys -x <file>` (keep it secret).
update-keys: gen
	xcodebuild -resolvePackageDependencies -project $(PROJECT) -scheme $(SCHEME) -derivedDataPath $(BUILD) >/dev/null
	$(SPARKLE_BIN)/generate_keys

clean:
	rm -rf $(BUILD) $(PROJECT)
