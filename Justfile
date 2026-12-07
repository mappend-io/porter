default: build

build *ARGS:
    cargo build {{ARGS}}

build-image LABEL:
    podman build -t porter:{{LABEL}} .

save-image LABEL: (build-image LABEL)
    mkdir -p dist
    rm -f dist/porter-{{LABEL}}.tar
    podman save porter:{{LABEL}} -o dist/porter-{{LABEL}}.tar

# The OWT data models the bundled Refined templates are generated from
data_models := env("OWT_DATA_MODELS", home_directory() / "proj/vantor/dapper/share/owt/data_model")
dm_sprint_63 := data_models / "OWT_Data_Model_internal_single_json_Sprint_63_v1_4b0edb70aa.json"
dm_release_8_0 := data_models / "OWT_Data_Model_internal_single_json_Release_v8_0_0_a9399f2c70.json"

# Regenerate every bundled OWT Refined template
templates: template-ngc template-owt-o template-rvct

# NGC: 1.0m leaf data at S2 L12, built with data model Sprint 63
template-ngc: (refined-template "refined-ste-8.0-ngc" "Refined STE 3D Terrain Pack 8.0 (NGC)" dm_sprint_63 "12" "1.0")

# OWT-O: 0.5m leaf data at S2 L13
template-owt-o: (refined-template "refined-ste-8.0-owt-o" "Refined STE 3D Terrain Pack 8.0 (OWT-O)" dm_release_8_0 "13" "0.5")

# RVCT: 0.5m leaf data at S2 L13, built with data model Release 8.0.0
template-rvct: (refined-template "refined-ste-8.0-rvct" "Refined STE 3D Terrain Pack 8.0 (RVCT)" dm_release_8_0 "13" "0.5")

# Generate an OWT Refined template into templates/bundled
refined-template ID NAME DATA_MODEL LEAF_LEVEL LEAF_RESOLUTION:
    cargo run -q -p templates --bin make-refined-template -- \
        --data-model "{{DATA_MODEL}}" \
        --terrain-leaf-level {{LEAF_LEVEL}} --leaf-texture-resolution {{LEAF_RESOLUTION}} \
        --id {{ID}} --name "{{NAME}}" \
        --output templates/bundled/{{ID}}.json
