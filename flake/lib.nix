{lib}: let
  isDerivation = value:
    builtins.isAttrs value && (value.type or null) == "derivation";

  isLinuxSystem = system:
    builtins.isString system && lib.hasSuffix "-linux" system;

  isDarwinSystem = system:
    builtins.isString system && lib.hasSuffix "-darwin" system;

  shouldValidateOutput = {
    system,
    validateOutputs,
  }: type:
    if !validateOutputs
    then false
    else if isLinuxSystem system
    then type != "darwin"
    else if isDarwinSystem system
    then !(lib.elem type ["nixos" "system-manager"])
    else true;

  validateNode = {
    system ? null,
    validateOutputs ? true,
  }: name: node:
    if !builtins.isAttrs node
    then ["node '${name}': must be an attribute set"]
    else let
      user = node.user or null;
      hostname = node.hostname or null;
      type = node.type or null;
      checkOutput = shouldValidateOutput {inherit system validateOutputs;} type;
    in
      (
        if checkOutput
        then
          lib.optional
          (!(node ? output) || !isDerivation node.output)
          "node '${name}': output must be a derivation"
        else
          lib.optional
          (!(node ? output))
          "node '${name}': output must be set"
      )
      ++ (lib.optional
        (!(builtins.isString user) || user == "")
        "node '${name}': user must be a non-empty string")
      ++ (lib.optional
        (!(builtins.isNull hostname || builtins.isString hostname)
          || (builtins.isString hostname && hostname == ""))
        "node '${name}': hostname must be null or a non-empty string")
      ++ (lib.optional
        (!(builtins.isNull type
          || (builtins.isString type && lib.elem type ["darwin" "nixos" "system-manager"])))
        "node '${name}': type must be null, darwin, nixos, or system-manager");

  validateNodesWith = {
    system ? null,
    validateOutputs ? true,
  }: nodes:
    if !builtins.isAttrs nodes
    then ["blzrd.nodes must be an attribute set"]
    else
      lib.concatLists
      (lib.mapAttrsToList (validateNode {inherit system validateOutputs;}) nodes);

  assertValidNodesWith = options: nodes: let
    validationErrors = validateNodesWith options nodes;
  in
    if validationErrors == []
    then nodes
    else
      throw ''
        Invalid blzrd.nodes configuration:
        ${lib.concatStringsSep "\n" validationErrors}
      '';

  validateNodes = validateNodesWith {};
  assertValidNodes = assertValidNodesWith {};

  checkNodes = {
    pkgs,
    nodes,
    system ? pkgs.stdenv.hostPlatform.system,
    validateOutputs ? false,
  }:
    builtins.seq
    (assertValidNodesWith {inherit system validateOutputs;} nodes)
    (pkgs.runCommand "blzrd-nodes-check" {} ''
      touch "$out"
    '');
in {
  inherit
    assertValidNodes
    assertValidNodesWith
    checkNodes
    validateNodes
    validateNodesWith
    ;
}
