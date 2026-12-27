// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

fn images(contents: &str, args: &[(&str, &str)]) -> PulledImages {
    let args = args
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    dockerfile_pulled_images(contents, &args)
}

/// A caller that must know every image is told when Docker might read the
/// file another way. The credentials of what is listed are not affected.
#[test]
fn a_file_docker_may_read_differently_names_no_image_for_certain() {
    for hidden in [
        // Frontends BuildKit finds and `# syntax=` alone does not show.
        "//syntax=evil:1\nFROM good\n",
        "// syntax=evil:1\nanything\n",
        "{\"syntax\": \"evil:1\"}",
        "#!/usr/bin/env docker\n# syntax=evil:1\nFROM good\n",
        // No heredoc for Docker, so it reads the lines in between.
        "FROM good\nRUN echo \"a <<EOT b\"\nCOPY --from=evil:1 /x /x\nRUN true \\\nEOT\n",
        "FROM good\nRUN echo ${A:- <<EOT}\nCOPY --from=evil:1 /x /x\nRUN true \\\nEOT}\n",
        "FROM good\nRUN echo it's <<EOT\nCOPY --from=evil:1 /x /x\nRUN true \\\nEOT\n",
        "FROM good\nRUN true \\ <<EOT\nCOPY --from=evil:1 /x /x\nRUN true \\\nEOT\n",
        "# escape=`\nFROM good\nRUN true \\ <<EOT\nCOPY --from=evil:1 /x /x\nRUN true `\nEOT\n",
        "# escape=`\nFROM good\nRUN echo `\" <<EOT \"\nCOPY --from=evil:1 /x /x\nRUN true `\nEOT\n",
        // Another terminator than the one read here.
        "FROM good\nRUN <<E\"O\"T\nEOT\nCOPY --from=evil:1 /x /x\nRUN true \\\nE\"O\"T\n",
        // A heredoc for Docker once the variable is empty.
        "FROM good\nRUN $A<<EOT\nFROM good AS evil\nEOT\nCOPY --from=evil /x /x\n",
        // The base image may set A.
        "FROM good\nARG A=good\nCOPY --from=$A /x /x\n",
    ] {
        assert!(images(hidden, &[]).all().is_err(), "{hidden}");
    }
    for plain in [
        "FROM good\nRUN <<EOT\nFROM nothing\nEOT\n",
        "FROM good\nRUN bash -c \"it's\" <<-'E_1'\nFROM nothing\n\tE_1\n",
        "FROM good\nCOPY <<\"EOT\" /etc/x\nFROM nothing\nEOT\n",
        "FROM good\nRUN echo $((1<<3)) && cat <<<\"${A:-x}\"\n",
        "FROM good\nRUN echo a\\ b \\\"c && cat <<<EOT\n",
        "ARG PRICE=5$ NOTE=\"it's é\"\nFROM good\nRUN echo é\nCOPY é /é\n",
        "# a note\nFROM \\\n  # another\n\n  good\n",
    ] {
        assert_eq!(images(plain, &[]).all(), Ok(set(&["good"])), "{plain}");
    }
}

/// Docker 29.5 (BuildKit 0.30) looks up `evil:1` for each of these, and it is
/// listed with the credentials of its registry.
#[test]
fn a_dollar_that_starts_no_name_and_quoted_braces_are_plain_text() {
    for value in [
        "5$",
        "\"5$\"",
        "$.",
        "$/",
        "$:x",
        "$=",
        "$'a'",
        "${X:-5$}",
        // Neither opens a reference, so the first `}` ends the word.
        "${X+\\${a}b}",
        "${X+'${'}b}",
        "${X+{a}b}",
    ] {
        let dockerfile = format!("ARG M={value}\nARG I=${{M:+evil:1}}\nFROM ${{I:-good}}\n");
        assert_eq!(
            images(&dockerfile, &[]).all(),
            Ok(set(&["evil:1"])),
            "{value}"
        );
    }
    // A quoted or escaped `}` does not end it, and a nested reference's own
    // does not either.
    for value in ["${X+'}'b}", "${X+\"}\"b}", "${X+\\}b}", "${X+${Y:-a}b}"] {
        let dockerfile = format!("ARG M={value}\nFROM ${{M:-evil:1}}\n");
        assert_eq!(
            images(&dockerfile, &[]).all(),
            Ok(set(&["evil:1"])),
            "{value}"
        );
    }
    // Docker refuses the name.
    assert!(images("FROM evil:1$\n", &[]).all().is_err());
}

/// Docker 29.5 (BuildKit 0.30) looks up `evil:1` for each of these.
#[test]
fn an_image_docker_pulls_is_named_or_said_to_be_unknown() {
    for dockerfile in [
        // Arguments every build has, though the file declares none.
        "FROM ${TARGETSTAGE:+evil:1}\n",
        "ARG B=${TARGETOSVERSION-good}\nFROM ${B:-evil:1}\n",
        "FROM ${BUILDOSVERSION:-evil:1}\n",
        // `$1` is `$1` and then `il`, `$?` is a variable, and so is `$é`.
        "FROM ev$1il:1\n",
        "FROM ev${1}il:1\n",
        "FROM ev$?il:1\n",
        "FROM ev$@il:1\n",
        "FROM evil:1$é\n",
        // Docker drops these words of an `ARG`, and a mark before a name.
        "ARG --x A=evil:1\nFROM ${A:-good}\n",
        "FROM \u{feff}evil:1\n",
        // The first `}` ends the word.
        "FROM ${NOPE:+{}evil:1\n",
        // Docker takes the last byte of `à` for a space.
        "FROM good\nRUN --mount=from=good,target=/à--mount=from=evil:1,target=/m true\n",
        // A frontend that reads the body as instructions.
        "# syntax=docker/dockerfile:1.2\nFROM good\nRUN true <<EOT\n\
             COPY --from=evil:1 /x /x\nRUN true \\\nEOT\n",
        "FROM good\nCOPY --\"from\"=evil:1 /x /x\n",
        "FROM good\nCOPY --fr\\om=evil:1 /x /x\n",
        "FROM --platform=linux/amd64 evil:1\n",
        "FROM -- evil:1\n",
        "FROM good\nRUN echo \\\\\nCOPY --from=evil:1 /x /x\n",
        "FROM good\nRUN --mount='target=/m,\"from=evil:1\"' true\n",
    ] {
        let all = images(dockerfile, &[]).all();
        assert!(
            all.as_ref().map_or(true, |all| all.contains("evil:1")),
            "{dockerfile}: {all:?}"
        );
    }
}

/// BuildKit puts a time where the file has `context`.
#[test]
fn a_value_buildkit_replaces_is_unknown() {
    assert!(images(
        "ARG SOURCE_DATE_EPOCH=context\nFROM good:$SOURCE_DATE_EPOCH\n",
        &[]
    )
    .all()
    .is_err());
}

#[test]
fn a_from_that_names_nothing_is_not_left_out() {
    for dockerfile in [
        "FROM\n",
        "FROM $NOPE\n",
        "ARG A=\nFROM good\nFROM $A\n",
        "FROM ''\n",
        "RUN true\n",
        "",
    ] {
        assert_eq!(
            images(dockerfile, &[]).all(),
            Err(PulledImagesError::NotKnownBeforeBuild),
            "{dockerfile}"
        );
    }
    assert_eq!(images("FROM scratch\n", &[]).all(), Ok(set(&[])));
}

/// `ONBUILD` runs in the stages that start from the one it is in, and in
/// no other: not in its own, and not in theirs.
#[test]
fn triggers_are_read_where_they_run() {
    let with = |trigger: &str, stages: &str| {
        images(&format!("FROM good AS a\nONBUILD {trigger}\n{stages}"), &[]).all()
    };
    for trigger in [
        "COPY --from=evil:1 /x /x",
        "RUN --mount=type=bind,from=evil:1,target=/m true",
        "copy \\\n --chmod=755 --from=evil:1 /x /x",
        "RUN --mount=from=evil:1,target=/m <<EOT\ntrue\nEOT",
    ] {
        assert_eq!(with(trigger, ""), Ok(set(&["good"])), "{trigger}");
        for stages in ["FROM a\n", "from A as b\nFROM b\n", "FROM other\nFROM a\n"] {
            let all = with(trigger, stages).unwrap_or_default();
            assert!(all.contains("evil:1"), "{trigger} {stages}: {all:?}");
        }
    }
    assert_eq!(
        with("COPY --from=a /x /x", "FROM a\n"),
        Ok(set(&["good"])),
        "a trigger can name a stage"
    );
    assert!(with("COPY --from=$A /x /x", "FROM a\n").is_err());
    // Which stage it starts from is known only while it is built.
    assert!(with("COPY --from=evil:1 /x /x", "FROM $TARGETSTAGE\n").is_err());
    // Docker reads a trigger with a backslash as its escape character.
    assert_eq!(
        images(
            "# escape=`\nFROM good AS a\nONBUILD COPY --fr\\om=ev\\il:1 /x /x\nFROM a\n",
            &[]
        )
        .all(),
        Ok(set(&["evil:1", "good"]))
    );
}

/// Many stages that each run a long trigger are given up on, not read.
#[test]
fn triggers_count_towards_the_limits() {
    let trigger = format!("ONBUILD RUN {}\n", "x".repeat(10_000));
    let dockerfile = format!("FROM good AS a\n{trigger}{}", "FROM a\n".repeat(200));
    assert!(images(&dockerfile, &[]).over_limit);
}

/// A builder without BuildKit takes a stage's name inside it for an image.
#[test]
fn a_stage_does_not_know_its_own_name() {
    for dockerfile in [
        "FROM good AS evil\nCOPY --from=evil /x /x\n",
        "FROM good AS evil\nRUN --mount=from=evil,target=/m true\n",
        "FROM good AS a\nONBUILD COPY --from=evil /x /x\nFROM a AS evil\n",
    ] {
        assert_eq!(
            images(dockerfile, &[]).all(),
            Ok(set(&["evil", "good"])),
            "{dockerfile}"
        );
    }
    assert_eq!(
        images("FROM good AS a\nFROM good AS A\nCOPY --from=a /x /x\n", &[]).all(),
        Ok(set(&["good"]))
    );
    // A number is a stage only as long as it can be an index.
    assert_eq!(
        images(
            "FROM good\nFROM good\nCOPY --from=0 /x /x\nCOPY --from=99999999999999999999 /x /x\n",
            &[]
        )
        .all(),
        Ok(set(&["99999999999999999999", "good"]))
    );
}

#[test]
fn the_frontend_decides_whether_heredoc_bodies_are_read() {
    let hidden = "FROM good\nRUN true <<EOT\nCOPY --from=evil:1 /x /x\nRUN true \\\nEOT\n";
    let script = "FROM good\nRUN <<EOT\nset -e\necho from evil\nEOT\n";
    for (syntax, reads_them) in [
        ("docker/dockerfile", true),
        ("docker/dockerfile:1", true),
        ("docker.io/docker/dockerfile:1.4", true),
        ("docker/dockerfile:1.14.0-labs", true),
        ("docker/dockerfile:1.3", false),
        ("docker/dockerfile:1.0-experimental", false),
        // The digest decides, and it can be of any version.
        ("docker/dockerfile:1.14.0@sha256:0", false),
        ("registry.example.com/docker/dockerfile:1", false),
    ] {
        let all = |body: &str| images(&format!("# syntax={syntax}\n{body}"), &[]).all();
        assert_eq!(all(hidden).is_ok(), reads_them, "{syntax}");
        // No frontend can build this one by reading the script.
        assert!(all(script).is_ok(), "{syntax}");
    }
    assert_eq!(
        images("# syntax=docker/dockerfile:1 more words\nFROM good\n", &[]).all(),
        Ok(set(&["docker/dockerfile:1", "good"]))
    );
}

fn set(images: &[&str]) -> BTreeSet<String> {
    images.iter().map(|image| image.to_string()).collect()
}

#[test]
fn lists_every_external_base_but_not_earlier_stages() {
    let pulled = images(
        "FROM --platform=$BUILDPLATFORM registry.example.com/team/builder:1 AS Build\n\
             RUN make\n\
             FROM build AS test\n\
             from node:22-slim\n\
             COPY --from=build /out /app\n\
             FROM scratch\n",
        &[],
    );
    assert_eq!(
        pulled.images,
        set(&["registry.example.com/team/builder:1", "node:22-slim"])
    );
    assert_eq!(pulled.unresolved, 0);
}

#[test]
fn copy_from_and_mount_from_images_are_pulled_but_stage_references_are_not() {
    let pulled = images(
        "FROM node:22 AS deps\n\
             FROM node:22\n\
             COPY --from=registry.example.com/tools/cli:2 /cli /usr/bin/cli\n\
             COPY --from=0 /a /b\n\
             COPY --from=deps /c /d\n\
             RUN --mount=type=bind,from=other.example.com:5000/data,target=/data \\\n\
                 --mount=type=cache,target=/cache cp /data/x /x\n\
             RUN --mount=type=bind,from=deps,target=/deps ls\n\
             ONBUILD COPY --from=later.example.com/img /x /y\n",
        &[],
    );
    assert_eq!(
        pulled.images,
        set(&[
            "node:22",
            "registry.example.com/tools/cli:2",
            "other.example.com:5000/data",
        ])
    );
    assert_eq!(pulled.unresolved, 0);
}

#[test]
fn the_syntax_frontend_is_pulled_and_the_build_argument_replaces_it() {
    let dockerfile = "# syntax=registry.example.com/frontend:1\nFROM node:22\n";
    assert_eq!(
        images(dockerfile, &[]).images,
        set(&["registry.example.com/frontend:1", "node:22"])
    );
    assert_eq!(
        images(dockerfile, &[(SYNTAX_BUILD_ARG, "docker/dockerfile:1")]).images,
        set(&["docker/dockerfile:1", "node:22"])
    );
    // Only at the top: a later `# syntax=` is a comment.
    assert_eq!(
        images("FROM node:22\n# syntax=registry.example.com/x\n", &[]).images,
        set(&["node:22"])
    );
}

#[test]
fn from_expands_global_args_with_build_arguments_overriding_defaults() {
    let dockerfile = "ARG REGISTRY=registry.example.com\n\
                          ARG BASE=${REGISTRY}/base\n\
                          ARG TAG\n\
                          FROM ${BASE}:${TAG:-latest}\n\
                          FROM \"$REGISTRY\"/quoted\n";
    assert_eq!(
        images(dockerfile, &[]).images,
        set(&[
            "registry.example.com/base:latest",
            "registry.example.com/quoted"
        ])
    );
    assert_eq!(
        images(
            dockerfile,
            &[("REGISTRY", "other.example.com"), ("TAG", "2")]
        )
        .images,
        set(&["other.example.com/base:2", "other.example.com/quoted"])
    );
    // A build argument the Dockerfile does not declare before `FROM` is
    // not visible there, and an undeclared name is empty.
    let pulled = images(
        "FROM ${HOST:-node}:22\nARG HOST\n",
        &[("HOST", "registry.example.com/x")],
    );
    assert_eq!(pulled.images, set(&["node:22"]));
}

/// Declaring a name again without a default does not clear it. In a stage
/// the global value comes first, then the one the stage already has.
#[test]
fn an_arg_repeated_without_a_default_keeps_its_value() {
    for (dockerfile, expected) in [
        (
            "ARG BASE=registry.example.com/base:1\nARG BASE\nFROM $BASE\n",
            "registry.example.com/base:1",
        ),
        (
            "FROM scratch\nARG IMG=registry.example.com/x\nARG IMG\nCOPY --from=$IMG /a /b\n",
            "registry.example.com/x",
        ),
        // The global has no value to replace the stage's with.
        (
            "ARG IMG\nFROM scratch\nARG IMG=registry.example.com/x\nARG IMG\n\
                 COPY --from=$IMG /a /b\n",
            "registry.example.com/x",
        ),
        (
            "ARG IMG=global.example.com/x\nFROM scratch\nARG IMG=registry.example.com/x\n\
                 ARG IMG\nCOPY --from=$IMG /a /b\n",
            "global.example.com/x",
        ),
        // A platform argument given a value keeps it too.
        (
            "ARG TARGETARCH=registry.example.com\nARG TARGETARCH\nFROM $TARGETARCH/x\n",
            "registry.example.com/x",
        ),
    ] {
        let pulled = images(dockerfile, &[]);
        assert_eq!(pulled.images, set(&[expected]), "{dockerfile}");
        assert_eq!(pulled.unresolved, 0, "{dockerfile}");
    }

    // A build argument still wins over the value kept.
    let pulled = images(
        "ARG BASE=registry.example.com/base:1\nARG BASE\nFROM $BASE\n",
        &[("BASE", "other.example.com/base:2")],
    );
    assert_eq!(pulled.images, set(&["other.example.com/base:2"]));

    // An `ENV` in between leaves the value unknown, not the earlier one.
    let pulled = images(
        "FROM scratch\nARG IMG=registry.example.com/x\nENV IMG=other.example.com/x\n\
             ARG IMG\nCOPY --from=$IMG /a /b\n",
        &[],
    );
    assert!(pulled.images.is_empty(), "{:?}", pulled.images);
    assert_eq!(pulled.unresolved, 1);
}

#[test]
fn a_registry_that_depends_on_an_unknown_value_is_unresolved() {
    for dockerfile in [
        "FROM ${TARGETARCH}.registry.example.com/app\n",
        "FROM $TARGETPLATFORM\n",
        "FROM node:${TARGETARCH}\n",
        "FROM node\nENV IMG=registry.example.com/x\nCOPY --from=$IMG /a /b\n",
        "FROM ${BROKEN\n",
        "FROM node\nRUN <<EOF\nnever ends\n",
    ] {
        let pulled = images(dockerfile, &[]);
        assert_eq!(pulled.unresolved, 1, "{dockerfile}");
        assert!(
            pulled
                .images
                .iter()
                .all(|image| !image.contains("registry.example.com")),
            "{dockerfile}: {:?}",
            pulled.images
        );
    }
    // An unknown value after the registry does not hide it.
    let pulled = images(
        "FROM registry.example.com/app:${TARGETARCH}\n\
             FROM node\nARG IMG=registry.example.com/y\nCOPY --from=$IMG /a /b\n",
        &[],
    );
    assert_eq!(pulled.unresolved, 0);
    assert_eq!(
        pulled
            .images
            .iter()
            .map(|image| image.split('/').next().unwrap_or_default().to_string())
            .collect::<BTreeSet<_>>(),
        set(&["registry.example.com", "node"])
    );
}

/// An `ARG` default with an unknown part keeps its known registry, as
/// the same reference written inline in the `FROM` does; only an unknown
/// host leaves it unresolved.
#[test]
fn an_arg_with_an_unknown_tag_keeps_its_registry() {
    let hosts = |pulled: &PulledImages| {
        pulled
            .images
            .iter()
            .map(|image| image.split('/').next().unwrap_or_default().to_string())
            .collect::<BTreeSet<_>>()
    };
    for dockerfile in [
        "ARG BASE=registry.example.com/team/base:${TARGETARCH}\nFROM ${BASE}\n",
        "ARG HOST=registry.example.com\nARG BASE=${HOST}/team/base:${TARGETARCH}\nFROM $BASE\n",
        "FROM node\nARG IMG=registry.example.com/tools:${TARGETARCH}\nCOPY --from=$IMG /a /b\n",
    ] {
        let pulled = images(dockerfile, &[]);
        assert_eq!(pulled.unresolved, 0, "{dockerfile}");
        assert!(
            hosts(&pulled).contains("registry.example.com"),
            "{dockerfile}: {:?}",
            pulled.images
        );
    }
    for dockerfile in [
        "ARG BASE=${TARGETARCH}.registry.example.com/team/base\nFROM ${BASE}\n",
        "ARG BASE=${TARGETARCH}\nFROM ${BASE}/team/base\n",
        // All unknown, so maybe empty: the fallback may or may not apply.
        "ARG BASE=${TARGETARCH}\nFROM ${BASE:-registry.example.com/team/base}\n",
    ] {
        let pulled = images(dockerfile, &[]);
        assert_eq!(pulled.unresolved, 1, "{dockerfile}");
        assert!(
            !hosts(&pulled).contains("registry.example.com"),
            "{dockerfile}: {:?}",
            pulled.images
        );
    }
}

/// Values that double line by line, whatever form the reference takes,
/// stop the scan before they are built, and nothing found so far is
/// reported either: the build gets no credentials.
#[test]
fn args_that_grow_past_the_limits_stop_the_scan_and_report_no_image() {
    let from = "FROM registry.example.com/base\n";
    let doubling = |first: &str, line: &str| format!("{first}{}", line.repeat(40));
    for (case, dockerfile) in [
        (
            "a plain reference",
            doubling("ARG A=x\n", "ARG A=$A$A\n") + from,
        ),
        (
            "distinct names",
            (1..40).fold("ARG A0=x\n".to_string(), |file, i| {
                format!("{file}ARG A{i}=$A{0}$A{0}\n", i - 1)
            }) + from,
        ),
        (
            "an alternative value",
            doubling("ARG A=x\n", "ARG A=${A:+$A$A}\n") + from,
        ),
        (
            "a default value",
            doubling("ARG A=x\n", "ARG A=${NONE:-$A$A}\n") + from,
        ),
        (
            "an alternative that is dropped",
            "ARG A=x\n".to_string() + &"ARG A=$A$A\n".repeat(16) + "ARG B=${NONE:+$A$A}\n" + from,
        ),
        (
            "an unknown value",
            doubling("ARG A=x$TARGETARCH\n", "ARG A=$A$A\n") + from,
        ),
        (
            "a stage, after an image was found",
            from.to_string() + &doubling("ARG A=x\n", "ARG A=$A$A\n"),
        ),
        (
            "the reference itself",
            "ARG A=x\n".to_string() + &"ARG A=$A$A\n".repeat(16) + "FROM $A$A\n" + from,
        ),
    ] {
        assert_eq!(
            images(&dockerfile, &[]),
            PulledImages {
                over_limit: true,
                ..Default::default()
            },
            "{case}"
        );
    }
}

/// Values that each stay within the limit still add up, also when one
/// replaces another, and so do names without a value.
#[test]
fn many_args_within_the_value_limit_reach_the_total_limit() {
    let value = "x".repeat(MAX_EXPANDED_VALUE_BYTES);
    let copies = MAX_EXPANDED_TOTAL_BYTES / MAX_EXPANDED_VALUE_BYTES;
    let names = MAX_EXPANDED_TOTAL_BYTES / DECLARATION_OVERHEAD_BYTES;
    for dockerfile in [
        format!("ARG A={value}\n{}", "ARG B=$A\n".repeat(copies)),
        format!("ARG{}\n", " N".repeat(names)),
        format!("FROM node\nENV{}\n", " N=1".repeat(names)),
    ] {
        let pulled = images(&(dockerfile + "FROM registry.example.com/base\n"), &[]);
        assert!(pulled.over_limit);
        assert!(pulled.images.is_empty());
    }
}

/// A quoted or escaped space belongs to the default: the words after it
/// are not declarations of their own, and those after the quote are.
#[test]
fn a_quoted_default_with_spaces_is_one_declaration() {
    for declaration in [
        "ARG CHOICE=\"use private\"",
        "ARG CHOICE='use private'",
        "ARG CHOICE=use\\ private",
        "ARG CHOICE=\"use \\\" private\"",
        "# escape=`\nARG CHOICE=use` private",
        "ARG CHOICE='ends with \\' OTHER=x",
        "ARG FIRST=\"a b\"  CHOICE=$FIRST",
    ] {
        let pulled = images(
            &format!("{declaration}\nFROM ${{CHOICE:+registry.example.com/base:1}}\n"),
            &[],
        );
        assert_eq!(
            pulled.images,
            set(&["registry.example.com/base:1"]),
            "{declaration}"
        );
        assert_eq!(pulled.unresolved, 0, "{declaration}");
    }

    // Text inside the quotes declares nothing, so it cannot name the
    // registry the build is thought to pull from.
    let pulled = images(
        "ARG HOST=other.example.com NOTE=\"was HOST=registry.example.com before\"\n\
             FROM ${HOST}/base\n",
        &[],
    );
    assert_eq!(pulled.images, set(&["other.example.com/base"]));

    // A quote that never ends leaves the value unknown.
    let pulled = images(
        "ARG CHOICE=\"use private\nFROM ${CHOICE:+registry.example.com/base}\n",
        &[],
    );
    assert!(pulled.images.is_empty(), "{:?}", pulled.images);
    assert_eq!(pulled.unresolved, 1);
}

/// A quoted value with spaces counts towards the limits like any other.
#[test]
fn quoted_args_with_spaces_are_bounded_too() {
    let dockerfile = format!(
        "ARG A=\"x y\"\n{}FROM registry.example.com/base\n",
        "ARG A=\"$A ${A:+$A}\"\n".repeat(40)
    );
    let pulled = images(&dockerfile, &[]);
    assert!(pulled.over_limit);
    assert!(pulled.images.is_empty());
}

/// Nesting is followed to a fixed depth, so it cannot exhaust the stack.
#[test]
fn references_nested_past_the_limit_stop_the_scan() {
    let nested = |depth: usize| {
        format!(
            "ARG A=x\nFROM {}registry.example.com/base{}\n",
            "${A:+".repeat(depth),
            "}".repeat(depth)
        )
    };
    let followed = images(&nested(MAX_REFERENCE_DEPTH), &[]);
    assert_eq!(followed.images, set(&["registry.example.com/base"]));
    assert!(!followed.over_limit);
    assert!(images(&nested(MAX_REFERENCE_DEPTH + 1), &[]).over_limit);
}

/// The limits are about what the Dockerfile grows: a value of exactly the
/// limit is kept, and a large build argument it only declares is not
/// counted, in however many stages.
#[test]
fn values_within_the_limits_do_not_stop_the_scan() {
    let value = "x".repeat(MAX_EXPANDED_VALUE_BYTES);
    let pulled = images(
        &format!("ARG A={value}\nFROM registry.example.com/base\n"),
        &[],
    );
    assert_eq!(pulled.images, set(&["registry.example.com/base"]));

    let large = "x".repeat(MAX_EXPANDED_TOTAL_BYTES);
    let dockerfile = format!(
        "ARG BUNDLE\n{}",
        "FROM registry.example.com/base\nARG BUNDLE\n".repeat(10)
    );
    let pulled = images(&dockerfile, &[("BUNDLE", large.as_str())]);
    assert_eq!(pulled.images, set(&["registry.example.com/base"]));
    assert!(!pulled.over_limit);
}

/// A `FROM` inside a heredoc body is data, not a stage.
#[test]
fn heredoc_bodies_are_not_read_as_instructions() {
    let pulled = images(
        "FROM node:22\nCOPY <<EOF /notes\nFROM registry.example.com/not-pulled\nEOF\n",
        &[],
    );
    assert_eq!(pulled.images, set(&["node:22"]));
}

#[test]
fn continuations_and_the_escape_directive_are_followed() {
    let pulled = images(
            "# escape=`\nFROM registry.example.com/`\nbase:1\nCOPY `\n  --from=other.example.com/x /a /b\n",
            &[],
        );
    assert_eq!(
        pulled.images,
        set(&["registry.example.com/base:1", "other.example.com/x"])
    );
}
