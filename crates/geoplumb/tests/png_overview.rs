use geoplumb::caps::ValueKind;
use geoplumb::encode::png_overview;
use geoplumb::tile::TILE_PX;

fn gray_alpha_tile_repeating_block(block: [[u8; 2]; 4]) -> Option<Vec<u8>> {
    let pixels: Vec<u8> = (0..TILE_PX * TILE_PX)
        .flat_map(|index| {
            let (column, row) = (index % TILE_PX, index / TILE_PX);
            block[row % 2 * 2 + column % 2]
        })
        .collect();
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, TILE_PX as u32, TILE_PX as u32);
    encoder.set_color(png::ColorType::GrayscaleAlpha);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&pixels)
        .unwrap();
    Some(out)
}

fn pixel_at_the_middle_of_each_quarter(overview: &[u8]) -> [[u8; 2]; 4] {
    let mut reader = png::Decoder::new(std::io::Cursor::new(overview))
        .read_info()
        .unwrap();
    let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
    reader.next_frame(&mut pixels).unwrap();
    [(64, 64), (192, 64), (64, 192), (192, 192)].map(|(column, row)| {
        let start = (row * TILE_PX + column) * 2;
        [pixels[start], pixels[start + 1]]
    })
}

const TRANSPARENT: [u8; 2] = [0, 0];

#[test]
fn a_categorical_overview_takes_the_value_first_to_reach_the_top_count_transparent_cells_included()
{
    let children = [
        [
            gray_alpha_tile_repeating_block([[3, 255], [5, 255], [5, 255], [3, 255]]),
            gray_alpha_tile_repeating_block([[9, 255], [9, 255], TRANSPARENT, TRANSPARENT]),
        ],
        [
            gray_alpha_tile_repeating_block([[9, 255], TRANSPARENT, TRANSPARENT, TRANSPARENT]),
            None,
        ],
    ];

    let overview = png_overview(&children, ValueKind::Categorical).unwrap();

    assert_eq!(
        pixel_at_the_middle_of_each_quarter(&overview),
        [[5, 255], [9, 255], TRANSPARENT, TRANSPARENT]
    );
}

#[test]
fn a_continuous_overview_averages_the_gray_of_opaque_cells_and_the_alpha_of_all_four() {
    let children = [
        [
            gray_alpha_tile_repeating_block([[10, 255], [11, 255], TRANSPARENT, TRANSPARENT]),
            gray_alpha_tile_repeating_block([[40, 100], [41, 201], TRANSPARENT, TRANSPARENT]),
        ],
        [None, gray_alpha_tile_repeating_block([[7, 255]; 4])],
    ];

    let overview = png_overview(&children, ValueKind::Continuous).unwrap();

    assert_eq!(
        pixel_at_the_middle_of_each_quarter(&overview),
        [[11, 128], [41, 75], TRANSPARENT, [7, 255]]
    );
}
