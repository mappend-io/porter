default: build

build *ARGS:
    cargo build {{ARGS}}

build-image LABEL:
    podman build -t porter:{{LABEL}} .

save-image LABEL: (build-image LABEL)
    mkdir -p dist
    rm -f dist/porter-{{LABEL}}.tar
    podman save porter:{{LABEL}} -o dist/porter-{{LABEL}}.tar

# The OWT data models the bundled Refined templates are generated from, as
# dapper's release tunable presets (share/tunable-presets) name them
data_models := env("OWT_DATA_MODELS", home_directory() / "proj/vantor/dapper/share/owt/data_model")
dm_release_8_0 := data_models / "OWT_Data_Model_internal_single_json_Release_v8_0_0_a9399f2c70.json"
dm_release_10_0 := data_models / "OWT_Data_Model_internal_single_json_Release_v10_0_0_3c782502fb.json"

# Regenerate every bundled OWT Refined template
templates: template-ngc template-owt-o template-rvct

# NGC (release-8.0-ngc): 1.0m leaf data at S2 L12, data model Release 10.0.0
template-ngc: (refined-template "refined-ste-8.0-ngc" "Refined STE 3D Terrain Pack 8.0 (NGC)" dm_release_10_0 "12" "1.0" "jpg")

# OWT-O (release-8.0-owt-o): 0.5m leaf data at S2 L13, 1.0m away from extracted
# and inset sources, WebP imagery, building models inlined into BuildingMdl.3tz
# (other points' models dropped), extracted vegetation and bridges, data model
# Release 10.0.0
template-owt-o: (refined-template "refined-ste-8.0-owt-o" "Refined STE 3D Terrain Pack 8.0 (OWT-O)" dm_release_10_0 "13" "0.5..1.0" "webp" "--inline-point-models AL013" "--extracted-models")

# RVCT (release-8.0): 0.5m leaf data at S2 L13, data model Release 8.0.0
template-rvct: (refined-template "refined-ste-8.0-rvct" "Refined STE 3D Terrain Pack 8.0 (RVCT)" dm_release_8_0 "13" "0.5" "jpg")

# Generate an OWT Refined template into templates/bundled
refined-template ID NAME DATA_MODEL LEAF_LEVEL LEAF_RESOLUTION IMAGERY_FORMAT *FLAGS:
    cargo run -q -p templates --bin make-refined-template -- \
        --data-model "{{DATA_MODEL}}" \
        --terrain-leaf-level {{LEAF_LEVEL}} --leaf-texture-resolution {{LEAF_RESOLUTION}} \
        --imagery-format {{IMAGERY_FORMAT}} {{FLAGS}} \
        --id {{ID}} --name "{{NAME}}" \
        --output templates/bundled/{{ID}}.json
