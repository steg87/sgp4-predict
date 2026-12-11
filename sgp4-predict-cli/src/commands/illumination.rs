use super::{pairs, prepare};
use crate::{
    cli::{IlluminationArgs, value_name},
    output,
};

pub fn run(args: IlluminationArgs) -> anyhow::Result<()> {
    let opts = args.tuning.build()?;
    let mut ctx = prepare(&args.common)?;

    let tuning = args.tuning.header_pairs();
    let refinement = args.refinement.header_pairs();
    let model = [("shadow-model", value_name(args.shadow_model))];
    ctx.write_args_header(
        "illumination",
        &args.common,
        &pairs(&[&model, &tuning, &refinement]),
    )?;

    let predictor = ctx.predictor.with_shadow_model(args.shadow_model.into());
    let windows =
        predictor.illumination_iter_with_opts(ctx.interval.clone(), opts, args.refinement.build());
    output::write_illumination(ctx.writer, ctx.format, windows)
}
